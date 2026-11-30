//! The install, uninstall, status, and verify chores, as `cargo xtask <task>`.
//!
//! The places things go are not guessable, so they live here instead of in your memory: a daemon goes in
//! `~/.local/libexec/mcp`, off `PATH`; only the `.socket` units are enabled, never the service; and the
//! Cockpit pages go somewhere else again. `cargo xtask install` is the whole procedure.
//!
//! Two rules keep uninstall safe, and the second is what makes the first enough. A unit must be named
//! `mcp-<backend>`, then nothing or a dash and a door. And it must be a plain file this tool wrote,
//! which it says on its first line. Uninstall reads the unit directory to find units for doors that
//! have since left the code, so the name alone decides nothing: other MCP daemons may keep units there
//! under the same `mcp-` prefix, and the marker is what keeps this tool off them.

use std::fs;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

const USAGE: &str = "\
usage: cargo xtask <task> [backend...] [--not backend]...

  install     [--no-ui] [--modern] [backend...]
                                       build, place everything, enable the sockets
  uninstall            [backend...]    reverse it, naming every file; a named backend
                                       need not be in the tree any more
  status                               what is installed, enabled and running
  verify               [backend...]    install each build in turn and ask the real clients

With no backend named, every backend under mcps/ is meant: the ones a person installs to use.
The two under mcps/examples/, demo and hello, are for building a backend of your own,
and are installed only when named. `--not <backend>` leaves one out: `install --not imap`.

`--modern` builds the daemons for MCP 2026-07-28. Without it they serve the older `initialize`
protocol, which every client here can speak. See mcps/libs/src/rpc_legacy.rs.
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (task, rest) = match args.split_first() {
        Some((task, rest)) => (task.as_str(), rest),
        None => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };

    let ui = !rest.iter().any(|a| a == "--no-ui");
    let modern = rest.iter().any(|a| a == "--modern");
    let mut named: Vec<String> = Vec::new();
    let mut left_out: Vec<String> = Vec::new();
    let mut args = rest.iter();
    while let Some(arg) = args.next() {
        if arg == "--not" {
            match args.next() {
                Some(name) => left_out.push(name.clone()),
                None => {
                    eprint!("--not needs a backend name\n\n{USAGE}");
                    return ExitCode::from(2);
                }
            }
        } else if !arg.starts_with('-') {
            named.push(arg.clone());
        }
    }
    let named = &named;
    let left_out = &left_out;

    let result = match task {
        "install" => install(&pick(named, left_out), ui, modern),
        "uninstall" => match pick_installed(named, left_out) {
            Ok(chosen) => uninstall(&chosen),
            Err(why) => Err(why),
        },
        // A report, so it covers the examples too when nothing is named.
        "status" => status(&if named.is_empty() {
            every_backend()
        } else {
            pick(named, left_out)
        }),
        "verify" => verify(&pick(named, left_out)),
        "-h" | "--help" => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        other => Err(format!("no such task: {other}\n\n{USAGE}")),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("xtask: {why}");
            ExitCode::FAILURE
        }
    }
}

// ---- where things go ------------------------------------------------------------------------------

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").expect("HOME"))
}

/// Where the daemons go: `~/.local/libexec/mcp`. Off `PATH` on purpose - nobody runs a daemon by hand,
/// and a daemon on `PATH` is one tab-complete away from a second copy of itself.
fn libexec() -> PathBuf {
    home().join(".local/libexec/mcp")
}

/// The socket of a door, by the name its registration carries. An agent starts `ncat` with no shell,
/// so nothing expands `$XDG_RUNTIME_DIR` there, and a registration names the full path.
fn socket(target: &str) -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default();
    PathBuf::from(runtime).join(format!("mcp-{target}.sock"))
}

/// The relay between an agent's stdio and a door, as an absolute path. An agent started from a desktop
/// session may have almost no `PATH`, so a registration names the program in full.
fn ncat() -> Option<PathBuf> {
    which("ncat")
}

/// Where the systemd user units go.
fn units() -> PathBuf {
    home().join(".config/systemd/user")
}

/// Where the Cockpit pages go.
fn cockpit() -> PathBuf {
    match std::env::var_os("XDG_DATA_HOME") {
        Some(dir) => PathBuf::from(dir).join("cockpit"),
        None => home().join(".local/share/cockpit"),
    }
}

/// The workspace root. This crate sits one level down, in `xtask/`, so the root is its parent.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

/// The backend names a person installs to use: every subdirectory of `mcps/` that has a `Cargo.toml`,
/// minus the shared `libs` crate, sorted.
fn backends() -> Vec<String> {
    crates_in("mcps")
}

/// The two backends that exist to be copied, under `mcps/examples/`. Installed only when named.
fn examples() -> Vec<String> {
    crates_in("mcps/examples")
}

/// Every backend there is, installable or example.
///
/// Two backends may not be named so that one plus a dash begins the other. A unit belongs to a backend
/// by its name and then a door, so `mcp-imap-sync.socket` reads as a door of `imap` as readily as a
/// backend of its own, and `install imap` would disable and delete it. The generated marker does not
/// help, because this tool wrote that file too. One check here is cheaper than teaching every place
/// that matches a unit name which doors exist, and it fails when a backend is added rather than when
/// one is uninstalled.
fn every_backend() -> Vec<String> {
    let mut all = backends();
    all.extend(examples());
    if let Some((name, other)) = clashing(&all) {
        panic!(
            "the backends `{name}` and `{other}` cannot both exist: a unit named for the second reads \
             as a door of the first, so installing one would remove the other's units. Rename one."
        );
    }
    all
}

/// The crate directory of a backend, wherever it is.
fn crate_dir(name: &str) -> PathBuf {
    let under_mcps = root().join("mcps").join(name);
    if under_mcps.exists() {
        under_mcps
    } else {
        root().join("mcps/examples").join(name)
    }
}

/// Every crate directory under `dir`, by name, sorted.
fn crates_in(dir: &str) -> Vec<String> {
    let mut found: Vec<String> = fs::read_dir(root().join(dir))
        .unwrap_or_else(|e| panic!("{dir}/: {e}"))
        .filter_map(Result::ok)
        .filter(|e| e.path().join("Cargo.toml").exists())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name != "libs")
        .collect();
    found.sort();
    found
}

/// The first pair of names where one plus a dash begins the other, if there is one.
fn clashing(names: &[String]) -> Option<(&str, &str)> {
    names.iter().find_map(|name| {
        names
            .iter()
            .find(|other| other.starts_with(&format!("{name}-")))
            .map(|other| (name.as_str(), other.as_str()))
    })
}

/// The backends a task acts on: the ones named on the command line, or every one under `mcps/` when
/// none is named, minus any `--not`. A name that is not a backend or an example stops the task.
fn pick(named: &[String], left_out: &[String]) -> Vec<String> {
    let all = every_backend();
    for name in named.iter().chain(left_out) {
        assert!(all.contains(name), "no such backend: {name} (have {all:?})");
    }
    let chosen = if named.is_empty() {
        backends()
    } else {
        named.to_vec()
    };
    chosen
        .into_iter()
        .filter(|name| !left_out.contains(name))
        .collect()
}

/// The backends an uninstall acts on. A name on the command line need not be in the tree: a backend
/// that was removed or renamed in the code can still be installed, and uninstall finds its files by
/// the naming rule and the marker, not by its crate. The name must still be one word, because a name
/// with a dash reads as a door of another backend and one with a slash is a path.
fn pick_installed(named: &[String], left_out: &[String]) -> Result<Vec<String>, String> {
    if named.is_empty() {
        return Ok(pick(named, left_out));
    }
    for name in named {
        let word = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if !word {
            return Err(format!(
                "`{name}` is not a backend name: use lowercase letters, digits, and `_`"
            ));
        }
    }
    Ok(named
        .iter()
        .filter(|name| !left_out.contains(name))
        .cloned()
        .collect())
}

/// Which protocol a build serves. `verify` installs each in turn.
#[derive(Clone, Copy, PartialEq)]
enum Era {
    Legacy,
    Modern,
}

impl Era {
    fn modern(self) -> bool {
        self == Era::Modern
    }

    fn label(self) -> &'static str {
        match self {
            Era::Legacy => "initialize era",
            Era::Modern => "MCP 2026-07-28",
        }
    }
}

/// One line of the verify report: what one client made of one door on one build.
struct Check {
    era: &'static str,
    client: &'static str,
    door: String,
    wanted: &'static str,
    saw: String,
}

impl Check {
    /// Whether the client did what this build should make it do. "refuses, naming our version" is met
    /// only when the refusal names `2026-07-28`, because that message is what an older-protocol client
    /// can show a person.
    fn ok(&self) -> bool {
        match self.wanted {
            "connects" => self.saw.starts_with("connected"),
            "refuses, naming our version" => {
                self.saw.starts_with("refused") && self.saw.contains("2026-07-28")
            }
            _ => false,
        }
    }
}

// ---- tasks ----------------------------------------------------------------------------------------

/// Build the daemons, place the binaries and units, enable the sockets, restart anything already
/// running onto the fresh build, build the Cockpit pages, and print the registration lines.
fn install(chosen: &[String], ui: bool, modern: bool) -> Result<(), String> {
    if chosen.iter().any(|name| name == "botparty") {
        run("python3", &["-c", "import websocket"])?;
    }
    match modern {
        true => {
            run("cargo", &["build", "--release", "--features", "modern"])?;
            println!("built for MCP 2026-07-28 - Claude Code can use this; OpenCode cannot.");
        }
        false => {
            run("cargo", &["build", "--release"])?;
            println!(
                "built for the `initialize` protocol - every client here can use this.\n\
                 Pass --modern for MCP 2026-07-28, which only Claude Code speaks."
            );
        }
    }

    // What each backend serves, filled in as the units are written and reused below.
    let mut serving: Vec<(String, Vec<Door>)> = Vec::new();
    let target = root().join("target/release");
    fs::create_dir_all(libexec()).map_err(|e| format!("{}: {e}", libexec().display()))?;
    fs::create_dir_all(units()).map_err(|e| format!("{}: {e}", units().display()))?;

    // An older install put our own relay, `mcpcat`, in these places. `ncat` replaces it, so remove the
    // copies. A registration that still names one fails until you replace it with a line printed below.
    let bin = std::env::var_os("XDG_BIN_HOME").map_or(home().join(".local/bin"), PathBuf::from);
    for old in [bin.join("mcpcat"), libexec().join("mcpcat")] {
        if fs::remove_file(&old).is_ok() {
            println!(
                "removed {}: register the agents again with the lines below",
                old.display()
            );
        }
    }

    for name in chosen {
        // The daemon binary carries a `d`, so the install dir shows which files are daemons. The package
        // keeps the plain name.
        let daemon = format!("{name}d");
        place(&target.join(&daemon), &libexec().join(&daemon), 0o755)?;
        if name == "botparty" {
            for (source, installed) in [
                ("delivery.py", "botparty-delivery.py"),
                ("claude.py", "botparty-claude.py"),
                ("agy.py", "botparty-agy.py"),
            ] {
                place(
                    &crate_dir(name).join("integrations").join(source),
                    &libexec().join(installed),
                    0o644,
                )?;
            }
            // Remove only the launcher link that an earlier Botparty install created.
            let launcher = libexec().join("codex_presence.py");
            let command = bin.join("botparty-codex");
            if fs::read_link(&command).ok().as_ref() == Some(&launcher) {
                remove(&command);
            }
            remove(&launcher);
            let plugin = libexec().join("botparty-opencode");
            fs::create_dir_all(&plugin).map_err(|error| error.to_string())?;
            for file in ["index.mjs", "tui.mjs", "package.json"] {
                place(
                    &crate_dir(name).join("integrations/opencode").join(file),
                    &plugin.join(file),
                    0o644,
                )?;
            }
        }

        // The binary is in place, so it can be asked what it serves, and every unit is written from the
        // answer. Adding a door is one edit to `const DOORS` and nothing else. Asked once here, and the
        // answer is carried to the enable list and the registration lines: it cannot change in between,
        // and a second ask after `daemon-reload` could fail with the units already written.
        let declared = doors(name, true)?;
        for door in &declared {
            write_unit(&units().join(door.unit()), &socket_unit(name, door))?;
        }
        let service = format!("mcp-{name}.service");
        let from = crate_dir(name).join("deploy").join(&service);
        let template = fs::read_to_string(&from).map_err(|e| format!("{}: {e}", from.display()))?;
        write_unit(
            &units().join(&service),
            &service_unit(name, &declared, &template)?,
        )?;

        // A door taken out of the code leaves a unit systemd would still start, so anything installed
        // under this backend's name that the daemon no longer declares is disabled and removed.
        let keep: Vec<String> = declared
            .iter()
            .map(Door::unit)
            .chain(std::iter::once(service))
            .collect();
        for unit in installed_units(name)? {
            if !keep.contains(&unit) {
                let _ = Command::new("systemctl")
                    .args(["--user", "disable", "--now", &unit])
                    .status();
                remove(&units().join(&unit));
            }
        }
        serving.push((name.clone(), declared));
    }

    run("systemctl", &["--user", "daemon-reload"])?;
    let mut stopped_for_new_socket = Vec::new();
    for (name, declared) in &serving {
        let service = format!("mcp-{name}.service");
        if is_active(&service) && declared.iter().any(|door| !is_active(&door.unit())) {
            // systemd cannot pass a new socket descriptor to an already running service.
            run("systemctl", &["--user", "stop", &service])?;
            stopped_for_new_socket.push(name.clone());
        }
    }
    for name in chosen {
        // Enable the sockets, not the service: the first connection starts the daemon, and it then
        // runs until it is stopped.
        let mut args = vec!["--user".to_owned(), "enable".to_owned(), "--now".to_owned()];
        args.extend(
            serving
                .iter()
                .filter(|(b, _)| b == name)
                .flat_map(|(_, doors)| doors.iter().map(Door::unit)),
        );
        run(
            "systemctl",
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        )?;
    }

    for name in &stopped_for_new_socket {
        run(
            "systemctl",
            &["--user", "start", &format!("mcp-{name}.service")],
        )?;
    }

    // Bring the running daemons onto the fresh binaries, but start nothing that was not already running.
    // `try-restart` only touches active units, so a daemon you stopped stays stopped. It does discard a
    // daemon's in-memory state, which is fine for now, since nothing persists it yet.
    for name in chosen {
        if stopped_for_new_socket.contains(name) {
            continue;
        }
        let _ = Command::new("systemctl")
            .args(["--user", "try-restart", &format!("mcp-{name}.service")])
            .status();
    }

    if ui {
        match which("bun") {
            Some(_) => {
                let mut args = vec!["run", "build.ts"];
                args.extend(chosen.iter().map(String::as_str));
                run_in(&root().join("ui"), "bun", &args)?
            }
            None => println!("(no bun on PATH, so the Cockpit pages were skipped)"),
        }
    }

    println!("\nRegister with an agent:\n");
    // One line per door, because each door is its own MCP. The `admin` door is the one the Cockpit page
    // dials, by the convention `ui/libs/transport.ts` holds, so it is left off the list: an agent that
    // should configure a backend is the exception, and the person adds that line by hand. From the
    // answer taken above, not a second ask: by here the units are written, reloaded and enabled, and a
    // daemon that failed to answer now would abort an install that has already happened.
    let relay = ncat().unwrap_or_else(|| PathBuf::from("ncat"));
    for door in serving.iter().flat_map(|(_, doors)| doors) {
        if door.fd == "admin" || door.fd == "delivery" {
            continue;
        }
        let target = door.target();
        println!(
            "  claude mcp add {target} -- {} -U {}",
            relay.display(),
            socket(target).display()
        );
    }
    println!("\nAdmin and delivery doors serve local integrations, so they are not listed.");
    println!(
        "\nOpenCode 2: opencode mcp add --global <backend-door> -- {} -U {}",
        relay.display(),
        socket("<backend-door>").display()
    );
    if ncat().is_none() {
        println!(
            "\nThere is no ncat on PATH. Install it first: on Fedora the package is nmap-ncat."
        );
    }

    // The tools the daemons mark as needing a person prompt on every call in Claude Code on their
    // own. Other clients do not read the marker, so hand the person the matching rules to paste.
    let risky: Vec<(String, String)> = serving
        .iter()
        .flat_map(|(name, doors)| {
            doors.iter().flat_map(move |door| {
                door.confirming
                    .iter()
                    .map(move |tool| (name.clone(), tool.clone()))
            })
        })
        .collect();
    println!("\nFor OpenCode 2, add these rules to the \"permissions\" array in opencode.jsonc:\n");
    for (name, _) in serving {
        println!("  {{\"action\": \"{name}_*\", \"resource\": \"*\", \"effect\": \"ask\"}},");
    }
    if !risky.is_empty() {
        println!(
            "\nLeave these on ask. The daemon marks them, and Claude Code asks before each call on its \
             own:\n"
        );
        for (name, tool) in &risky {
            println!("  {name}_{tool}");
        }
    }
    Ok(())
}

/// Install each build in turn and ask the real clients what they make of it.
///
/// `cargo test` drives the daemon with a client of ours, which proves the two builds behave the same but
/// says nothing about what a third-party client does with the bytes. That is where the real faults have
/// been: a caching field only Claude Code noticed was missing, and a client release that stopped probing.
/// This closes the cheap half - connect, handshake, list. Calling a tool stays manual, because it costs
/// tokens and is not deterministic.
fn verify(chosen: &[String]) -> Result<(), String> {
    let mut checks = Vec::new();

    for era in [Era::Legacy, Era::Modern] {
        println!("\n----- building and installing for {} -----", era.label());
        install(chosen, false, era.modern())?;
        stop_running(chosen);
        answering(chosen)?;
        let dialled = targets(chosen)?;
        ask_claude(&dialled, era, &mut checks);
        ask_opencode(&dialled, era, &mut checks);
    }

    println!("\n----- restoring the default build -----");
    install(chosen, false, false)?;
    stop_running(chosen);
    answering(chosen)?;

    println!(
        "\n{:<5}{:<16}{:<10}{:<15}{:<30}saw",
        "", "build", "client", "door", "expected"
    );
    let mut failed = 0;
    for c in &checks {
        let mark = if c.ok() { "ok  " } else { "FAIL" };
        if !c.ok() {
            failed += 1;
        }
        println!(
            "{mark} {:<16}{:<10}{:<15}{:<30}{}",
            c.era, c.client, c.door, c.wanted, c.saw
        );
    }
    match failed {
        0 => {
            println!("\n{} checks, all as expected.", checks.len());
            Ok(())
        }
        n => Err(format!("{n} of {} checks did not match", checks.len())),
    }
}

/// Stop each chosen backend's service, so the next connection starts it on the binary just installed.
///
/// `install` uses `try-restart`, which turns a trivial daemon over at once. A daemon holding a live
/// connection and its process-lifetime lock can outlive the restart by a moment, though, long enough
/// for a check to reach the old build and read the wrong answer. That is exactly what made a `--modern`
/// caldav and imap look like they still spoke the old handshake. `stop` waits for the process to exit,
/// which releases the lock; the socket stays enabled, so the next `ping` in `answering` activates the
/// fresh binary. `reset-failed` clears a unit that an earlier lock race had already left failed.
fn stop_running(chosen: &[String]) {
    for name in chosen {
        let service = format!("mcp-{name}.service");
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &service])
            .status();
        let _ = Command::new("systemctl")
            .args(["--user", "reset-failed", &service])
            .status();
    }
}

/// Every door of every chosen backend, by the name its registration carries.
fn targets(chosen: &[String]) -> Result<Vec<String>, String> {
    let mut all = Vec::new();
    for name in chosen {
        all.extend(doors(name, false)?.iter().map(|d| d.target().to_owned()));
    }
    Ok(all)
}

/// Wait until every door answers a request.
///
/// Liveness is a protocol round trip, never "the process is running". Any reply counts, including a
/// refusal: the two builds disagree about what a bare `ping` means, and either answer proves a daemon is
/// on the other end of the socket.
fn answering(chosen: &[String]) -> Result<(), String> {
    for target in targets(chosen)? {
        let mut last = "never started".to_owned();
        for _ in 0..60 {
            match round_trip(&target) {
                Ok(_) => {
                    last.clear();
                    break;
                }
                Err(why) => {
                    last = why;
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
        if !last.is_empty() {
            return Err(format!("{target} never answered: {last}"));
        }
    }
    Ok(())
}

/// Send one `ping` to a door and return the reply. Closing the write half tells the daemon that no
/// more input comes, and the daemon still owes the reply.
fn round_trip(target: &str) -> Result<String, String> {
    let mut stream = UnixStream::connect(socket(target)).map_err(|e| e.to_string())?;
    stream
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":{}}\n")
        .and_then(|()| stream.shutdown(Shutdown::Write))
        .map_err(|e| e.to_string())?;

    let mut out = String::new();
    stream.read_to_string(&mut out).map_err(|e| e.to_string())?;
    let reply = out.trim().to_owned();
    match reply.is_empty() {
        true => Err("no reply".to_owned()),
        false => Ok(reply),
    }
}

/// Register every door with Claude Code in a scratch directory, ask it to list them, then remove them
/// again.
fn ask_claude(dialled: &[String], era: Era, checks: &mut Vec<Check>) {
    let Some(claude) = which("claude") else {
        println!("  claude: not installed, skipping");
        return;
    };
    let Some(ncat) = ncat() else {
        println!("  claude: no ncat on PATH, skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("mcp-verify-{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);

    for door in dialled {
        let _ = Command::new(&claude)
            .current_dir(&dir)
            .args(["mcp", "add", door, "--scope", "local", "--"])
            .arg(&ncat)
            .arg("-U")
            .arg(socket(door))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    let mut listing = Command::new(&claude);
    listing.current_dir(&dir).args(["mcp", "list"]);
    // Claude Code 2.1.238 hides the newer protocol behind this: without it the client sends `initialize`
    // and never probes, so it cannot reach a modern build. Left unset for the older build, which is what
    // a person gets without knowing about the flag.
    if era.modern() {
        listing.env("MCP_PROTOCOL_NEGOTIATION", "auto");
    }
    let said = match listing.output() {
        Ok(out) => String::from_utf8_lossy(&out.stdout).into_owned(),
        Err(e) => format!("cannot run claude: {e}"),
    };

    for door in dialled {
        let _ = Command::new(&claude)
            .current_dir(&dir)
            .args(["mcp", "remove", door, "-s", "local"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        checks.push(Check {
            era: era.label(),
            client: "claude",
            door: door.clone(),
            // Claude Code speaks both protocols, so it is expected to connect on either build.
            wanted: "connects",
            saw: read_claude(&said, door),
        });
    }
    let _ = fs::remove_dir_all(&dir);
}

/// Read one door's line out of `claude mcp list`: connected, refused with the reason, or not listed.
fn read_claude(said: &str, door: &str) -> String {
    let Some(line) = said.lines().find(|l| l.starts_with(&format!("{door}: "))) else {
        return "not listed".to_owned();
    };
    match line.contains("Connected") {
        true => "connected".to_owned(),
        false => format!("refused - {}", tail(line)),
    }
}

/// Register every door with OpenCode in a scratch config, ask it to list them, then discard the config.
///
/// OpenCode has no project-scoped registration like Claude Code. `OPENCODE_CONFIG` names one more
/// config file, read on top of the person's own, so the scratch file adds the doors and the one in
/// `~/.config/opencode` is never written. Every door verify built gets a row here, and a door OpenCode
/// fails to list is a failure.
fn ask_opencode(dialled: &[String], era: Era, checks: &mut Vec<Check>) {
    let Some(opencode) = which("opencode") else {
        println!("  opencode: not installed, skipping");
        return;
    };

    let Some(ncat) = ncat() else {
        println!("  opencode: no ncat on PATH, skipping");
        return;
    };
    let relay = json_escape(&ncat.to_string_lossy());
    let entries: Vec<String> = dialled
        .iter()
        .map(|door| {
            let d = json_escape(door);
            let sock = json_escape(&socket(door).to_string_lossy());
            format!(
                "\"{d}\":{{\"type\":\"local\",\"command\":[\"{relay}\",\"-U\",\"{sock}\"],\"enabled\":true}}"
            )
        })
        .collect();
    let config = format!("{{\"mcp\":{{{}}}}}", entries.join(","));
    let config_path =
        std::env::temp_dir().join(format!("mcp-verify-opencode-{}.json", std::process::id()));
    if let Err(e) = fs::write(&config_path, &config) {
        println!("  opencode: cannot write the scratch config: {e}");
        return;
    }

    let said = match Command::new(&opencode)
        .args(["mcp", "list"])
        .env("OPENCODE_CONFIG", &config_path)
        .output()
    {
        Ok(out) => plain(&String::from_utf8_lossy(&out.stdout)),
        Err(e) => format!("cannot run opencode: {e}"),
    };
    let _ = fs::remove_file(&config_path);

    for door in dialled {
        checks.push(Check {
            era: era.label(),
            client: "opencode",
            door: door.clone(),
            // OpenCode speaks only the older protocol, so a modern build must turn it away, and the
            // refusal has to name the version or the person reading it learns nothing.
            wanted: match era {
                Era::Legacy => "connects",
                Era::Modern => "refuses, naming our version",
            },
            saw: read_opencode(&said, door),
        });
    }
}

/// Read one door's status out of `opencode mcp list`. The reason for a refusal sits on the next line,
/// behind the box-drawing the listing is made of.
fn read_opencode(said: &str, door: &str) -> String {
    let mut lines = said.lines().peekable();
    while let Some(line) = lines.next() {
        let word: Vec<&str> = line.split_whitespace().collect();
        if word.len() >= 3 && word[2] == door && (word[1] == "✓" || word[1] == "✗") {
            if word[1] == "✓" {
                return "connected".to_owned();
            }
            let why = lines
                .peek()
                .map(|l| l.trim_matches(|c: char| c.is_whitespace() || c == '│'))
                .unwrap_or("");
            return format!("refused - {why}");
        }
    }
    "not listed".to_owned()
}

/// Escape a string for a JSON double-quoted value. A filesystem path or a door name can carry only `\`
/// and `"` of the characters JSON reserves, so those two are all this handles; xtask has no JSON writer.
fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The last readable part of a line, after a path or a marker in front of it. The separator is an em
/// dash because Claude Code writes one. It is here as data, not prose, so do not change it.
fn tail(line: &str) -> String {
    line.rsplit("\u{2014} ")
        .next()
        .unwrap_or(line)
        .trim()
        .to_owned()
}

/// Strip the ANSI colour codes, so a status line reads as words.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        // An escape runs to the letter that ends it.
        for c in chars.by_ref() {
            if c.is_ascii_alphabetic() {
                break;
            }
        }
    }
    out
}

/// Reverse an install: disable and remove the sockets and units, and remove the daemon and its page. Only a unit this tool wrote is removed, so nothing
/// here can touch another `mcp-` daemon.
///
/// Units installed before this tool began marking them are not removed, because nothing in them says
/// they are ours. Run `cargo xtask install <name>` once and they are rewritten with the marker, which is
/// what you would do before uninstalling anyway.
fn uninstall(chosen: &[String]) -> Result<(), String> {
    for name in chosen {
        let mut args = vec![
            "--user".to_owned(),
            "disable".to_owned(),
            "--now".to_owned(),
        ];
        let installed = installed_units(name)?;
        args.extend(installed.iter().filter(|u| u.ends_with(".socket")).cloned());
        let _ = Command::new("systemctl").args(&args).status();
        // Disabling a socket stops the listener, never the service behind it. Without this the daemon
        // keeps running, holding the passed descriptors, after its units and its binary are gone.
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &format!("mcp-{name}.service")])
            .status();

        for unit in installed {
            remove(&units().join(unit));
        }
        remove(&libexec().join(format!("{name}d")));
        if name == "botparty" {
            remove(&libexec().join("botparty-delivery.py"));
            remove(&libexec().join("botparty-claude.py"));
            remove(&libexec().join("botparty-agy.py"));
            let launcher = libexec().join("codex_presence.py");
            let bin =
                std::env::var_os("XDG_BIN_HOME").map_or(home().join(".local/bin"), PathBuf::from);
            let command = bin.join("botparty-codex");
            if fs::read_link(&command).ok().as_ref() == Some(&launcher) {
                remove(&command);
            }
            remove(&launcher);
            remove(&libexec().join("botparty-opencode"));
        }
        remove(&cockpit().join(name));
    }

    run("systemctl", &["--user", "daemon-reload"])
}

/// Print what is installed, enabled, and running, one row per backend.
fn status(chosen: &[String]) -> Result<(), String> {
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_default();
    println!(
        "{:<16} {:<9} {:<8} {:<8} {:<5} doors",
        "backend", "installed", "sockets", "daemon", "page"
    );
    for name in chosen {
        let installed = libexec().join(format!("{name}d")).exists();
        // What the daemon declares, not what is installed. A door whose unit never got written is then
        // visibly missing here, rather than absent from the report altogether.
        let asked = doors(name, false);
        let declared = asked.as_deref().unwrap_or(&[]);
        // Every door must be up. The daemon refuses to start unless it is handed all of them, so a
        // partial set is not "half working" - report it as not up.
        let sockets = !declared.is_empty() && declared.iter().all(|d| is_active(&d.unit()));
        let daemon = is_active(&format!("mcp-{name}.service"));
        let page = cockpit().join(name).join("index.html").exists();

        // A door is listed by the name its unit pins, with `!` when its socket file is missing.
        let shown: Vec<String> = declared
            .iter()
            .map(|d| {
                let there = Path::new(&runtime)
                    .join(format!("{}.sock", d.stem))
                    .exists();
                format!("{}{}", d.fd, if there { "" } else { "!" })
            })
            .collect();

        println!(
            "{name:<16} {:<9} {:<8} {:<8} {:<5} {}",
            yes(installed),
            yes(sockets),
            yes(daemon),
            yes(page),
            match (&asked, shown.is_empty()) {
                // Why the doors could not be read, rather than a row that looks like a backend with none.
                (Err(why), _) => format!("? {why}"),
                (Ok(_), true) => "(none)".to_owned(),
                (Ok(_), false) => shown.join(", "),
            }
        );
    }
    println!("\n`!` marks a door whose socket file is not present.");
    // The `page` column says a page is installed, not that it can reach anything. This is the only place
    // that holds both paths at once, so it is where a mismatch has to be reported.
    if let Some(expected) = page_runtime_dir()
        && Path::new(&runtime) != expected
    {
        println!(
            "\nnote: XDG_RUNTIME_DIR is {runtime}, and a Cockpit page looks in {}.",
            expected.display()
        );
        println!("      The pages cannot reach these sockets.");
    }
    Ok(())
}

/// Where a Cockpit page looks for the sockets.
///
/// `ui/libs/transport.ts` builds `/run/user/<uid>`, because a page runs in a browser and cannot read an
/// environment variable. systemd defines the per-user runtime directory as exactly that path, so the page
/// and the daemon agree in every login session. They disagree when someone sets `XDG_RUNTIME_DIR` by
/// hand, as the test harness does, and then the daemon is listening where no page can reach it.
///
/// `/proc/self` is owned by this process's uid, which is the uid without a `libc` dependency.
fn page_runtime_dir() -> Option<PathBuf> {
    let uid = fs::metadata("/proc/self").ok()?.uid();
    Some(PathBuf::from(format!("/run/user/{uid}")))
}

// ---- plumbing -------------------------------------------------------------------------------------

/// One door, as its own daemon reports it.
///
/// `fd` is the name the unit must pin with `FileDescriptorName=`, `stem` is the name the socket file and
/// the unit share, and `description` is the line the unit carries.
struct Door {
    fd: String,
    stem: String,
    /// The tools on this door whose every call the client should put to the person, from the fourth
    /// field of `--doors`. Empty for a build from before the field existed.
    confirming: Vec<String>,
    description: String,
}

impl Door {
    /// The name of the door in a registration, which is the stem without the `mcp-` the units carry.
    fn target(&self) -> &str {
        self.stem.strip_prefix("mcp-").unwrap_or(&self.stem)
    }

    fn unit(&self) -> String {
        format!("{}.socket", self.stem)
    }
}

/// Ask a backend what doors it declares.
///
/// The `const DOORS` in the backend is the only place a door is named. Which units to write, which to
/// enable, what to register with an agent, what `status` prints: all of it comes from this one answer,
/// so a door cannot exist in one of those places and be missing from another. The daemon prints the
/// list when it is passed `--doors`, and starts no listener.
///
/// `prefer_built` picks which binary answers when both exist; see [`daemon_bin`].
fn doors(name: &str, prefer_built: bool) -> Result<Vec<Door>, String> {
    let bin = daemon_bin(name, prefer_built)?;
    // A build from before `--doors` existed ignores the flag and goes on to serve, which would bind the
    // socket this daemon's unit owns and never return. So it is given a deadline and killed.
    let mut child = Command::new(&bin)
        .arg("--doors")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", bin.display()))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{} did not answer --doors, so it is a build from before the daemon could be \
                     asked. `cargo xtask install {name}` replaces it.",
                    bin.display()
                ));
            }
            Err(e) => return Err(format!("{}: {e}", bin.display())),
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("{}: {e}", bin.display()))?;
    if !out.status.success() {
        return Err(format!(
            "{} --doors failed: {}",
            bin.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    let said = String::from_utf8_lossy(&out.stdout);
    let mut found = Vec::new();
    for line in said.lines().filter(|l| !l.is_empty()) {
        // splitn, so a tab inside the description, the last field, cannot cut the ones before it. A
        // build from before the confirming field printed three fields, and its description lands in
        // the third slot; treat that as a door with an empty confirming list.
        let mut field = line.splitn(4, '\t');
        let door = match (field.next(), field.next(), field.next(), field.next()) {
            (Some(fd), Some(stem), Some(confirming), Some(description)) => Door {
                fd: fd.to_owned(),
                stem: stem.to_owned(),
                confirming: confirming
                    .split(',')
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                    .collect(),
                description: description.to_owned(),
            },
            (Some(fd), Some(stem), Some(description), None) => Door {
                fd: fd.to_owned(),
                stem: stem.to_owned(),
                confirming: Vec::new(),
                description: description.to_owned(),
            },
            _ => {
                return Err(format!(
                    "{} printed a door we cannot read: {line:?}",
                    bin.display()
                ));
            }
        };
        found.push(door);
    }
    match found.is_empty() {
        true => Err(format!("{} declares no doors", bin.display())),
        false => Ok(found),
    }
}

/// The binary to ask, when a freshly built one and an installed one both exist.
///
/// `install` wants the build it is about to place, so the units it writes match the doors that binary
/// will serve. Everything else wants the installed one, because it is reporting the machine: `status`
/// asking a local build would list a door that has no unit, or stop listing one whose unit is still
/// installed and enabled - which is the leftover the install-time cleanup exists to catch.
fn daemon_bin(name: &str, prefer_built: bool) -> Result<PathBuf, String> {
    let built = root().join(format!("target/release/{name}d"));
    let installed = libexec().join(format!("{name}d"));
    let order = match prefer_built {
        true => [built, installed],
        false => [installed, built],
    };
    order
        .into_iter()
        .find(|p| p.exists())
        .ok_or_else(|| format!("no {name}d binary yet; `cargo xtask install {name}` builds one"))
}

/// The `.socket` unit for one door.
///
/// Generating this is what makes `FileDescriptorName=` correct by construction. Set by hand it is a
/// trap: systemd otherwise names the descriptor after the unit file, suffix and all, while the daemon
/// looks for the door's own name, and it refuses to start when the two disagree.
fn socket_unit(name: &str, door: &Door) -> String {
    format!(
        "{GENERATED} from the doors {name}d declares. Editing it here does\n\
         # nothing: the next install overwrites it. Change `const DOORS` in {dir}/src/main.rs.\n\
         [Unit]\n\
         Description={description}\n\
         \n\
         [Socket]\n\
         ListenStream=%t/{stem}.sock\n\
         FileDescriptorName={fd}\n\
         SocketMode=0600\n\
         Service=mcp-{name}.service\n\
         \n\
         [Install]\n\
         WantedBy=sockets.target\n",
        description = door.description,
        stem = door.stem,
        fd = door.fd,
        dir = crate_dir(name)
            .strip_prefix(root())
            .unwrap_or(&crate_dir(name))
            .display(),
    )
}

/// The service unit, with its `Requires=` written from the declared doors.
///
/// The daemon is handed every socket or refuses to start, so the list must name them all. Everything
/// else in the unit is genuinely this backend's own - what to run, where its environment comes from, how
/// it restarts - and stays in `deploy/`.
fn service_unit(name: &str, doors: &[Door], template: &str) -> Result<String, String> {
    let sockets: Vec<String> = doors.iter().map(Door::unit).collect();
    // The section header has to be a line of its own. Matching the substring anywhere would splice the
    // block into a comment that happens to mention `[Unit]`, leaving the whole of it, `Requires=`
    // included, inside that comment. systemd would then hand the daemon one socket and it would refuse
    // to start, with nothing in the unit to show why.
    // The first line is what makes this file ours to remove later: `installed_units` skips anything
    // without it. Without the marker the service unit survives an uninstall that has already deleted
    // the binary it names, leaving a unit pointing at nothing.
    let mut out = format!(
        "{GENERATED} from {dir}/deploy/mcp-{name}.service. Editing it\n\
         # here does nothing: the next install overwrites it.\n",
        dir = crate_dir(name)
            .strip_prefix(root())
            .unwrap_or(&crate_dir(name))
            .display()
    );
    let mut placed = false;
    for line in template.lines() {
        out.push_str(line);
        out.push('\n');
        if !placed && line.trim() == "[Unit]" {
            out.push_str(&format!(
                "# Generated from the doors {name}d declares. Whichever door takes the first \
                 connection,\n# the daemon is handed all of them.\nRequires={}\n",
                sockets.join(" ")
            ));
            placed = true;
        }
    }
    match placed {
        true => Ok(out),
        false => Err(format!(
            "{}/deploy/mcp-{name}.service has no [Unit] line to put Requires= under",
            crate_dir(name).display()
        )),
    }
}

/// The first line of every unit this tool writes. Nothing is ever removed from the unit directory
/// unless it carries this, so a file we did not write is a file we do not touch.
const GENERATED: &str = "# Generated by `cargo xtask install`";

/// Write a generated unit, staging it beside the target and renaming over it.
///
/// Never `fs::write` here. That follows a symlink and overwrites whatever it points at, and a unit
/// directory often holds symlinks into other checkouts. A rename replaces the directory entry instead, and
/// it is atomic, so an interrupted install cannot leave a half-written unit that passes an existence
/// check. A symlink in the way is refused outright: the name belongs to something else, and that is for
/// a person to sort out, not for this to overwrite.
fn write_unit(to: &Path, text: &str) -> Result<(), String> {
    if to.is_symlink() {
        return Err(format!(
            "{} is a symlink, so it belongs to something else - most likely another project that \
             keeps its units here. Rename this backend, or remove that link first.",
            to.display()
        ));
    }
    // Appended, not `with_extension`, which would replace `.socket` and `.service` and stage both of a
    // backend's units to the same `mcp-<name>.xtask-new`.
    let mut staged = to.as_os_str().to_owned();
    staged.push(".xtask-new");
    let staged = PathBuf::from(staged);
    fs::write(&staged, text).map_err(|e| format!("{}: {e}", staged.display()))?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o644))
        .map_err(|e| format!("{}: {e}", staged.display()))?;
    fs::rename(&staged, to).map_err(|e| format!("{}: {e}", to.display()))?;
    println!("  {}", to.display());
    Ok(())
}

/// The units in the unit directory that this tool wrote for this backend.
///
/// Read from the directory rather than derived, so a unit left behind by a door that has since been
/// deleted from the code is still found. Two things must both hold before a file is in this list, and
/// the second is what makes the first safe.
///
/// The name must be `mcp-<name>` followed by nothing, or by `-` and a door. That alone is not enough:
/// other MCP daemons may keep their units here too, and a `mcp-bridge-health.service` of theirs
/// matches a backend called `bridge` by that rule while belonging to something else entirely. So the file must also be a plain file we wrote, carrying [`GENERATED`].
/// A symlink is never read for the marker, never written through, and never removed.
fn installed_units(name: &str) -> Result<Vec<String>, String> {
    let dir = units();
    let listing = match fs::read_dir(&dir) {
        Ok(listing) => listing,
        // Nothing installed yet is not a failure. Anything else is, and must not read as "nothing to do".
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };

    let mut found = Vec::new();
    for entry in listing {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        // Keep the OsString: a name that is not UTF-8 must not become a different name that `remove`
        // then quietly fails to find.
        let file = entry.file_name();
        let Some(text) = file.to_str() else { continue };
        if !named_for(text, name) {
            continue;
        }
        let path = dir.join(&file);
        if path.is_symlink() {
            continue;
        }
        if fs::read_to_string(&path).is_ok_and(|t| t.starts_with(GENERATED)) {
            found.push(text.to_owned());
        }
    }
    found.sort();
    Ok(found)
}

/// Whether a unit file is named for this backend: `mcp-<name>`, then nothing or `-` and a door. So
/// `mcp-hello2.socket` is never taken for a door of `hello`. This settles the name only - see
/// [`installed_units`] for why the name on its own does not settle ownership.
fn named_for(file: &str, name: &str) -> bool {
    let Some(stem) = file
        .strip_suffix(".socket")
        .or_else(|| file.strip_suffix(".service"))
    else {
        return false;
    };
    match stem.strip_prefix(&format!("mcp-{name}")) {
        Some(rest) => rest.is_empty() || rest.starts_with('-'),
        None => false,
    }
}

/// Install a file by copying it to a scratch name beside the target and renaming over the target.
///
/// Writing the destination directly can fail outright: overwriting a running binary gives `ETXTBSY`.
/// Rename avoids that, since it only replaces a directory entry, and it is atomic, so an interrupted
/// install never leaves a half-written file in the target slot.
fn place(from: &Path, to: &Path, mode: u32) -> Result<(), String> {
    let staged = to.with_extension("xtask-new");
    fs::copy(from, &staged)
        .map_err(|e| format!("{} -> {}: {e}", from.display(), staged.display()))?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("{}: {e}", staged.display()))?;
    fs::rename(&staged, to).map_err(|e| format!("{}: {e}", to.display()))?;
    println!("  {}", to.display());
    Ok(())
}

/// Remove a file or directory. Something already gone is not an error; it is skipped in silence.
fn remove(path: &Path) {
    let outcome = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    match outcome {
        Ok(()) => println!("  removed {}", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => println!("  {}: {e}", path.display()),
    }
}

fn run(program: &str, args: &[&str]) -> Result<(), String> {
    run_in(&root(), program, args)
}

fn run_in(dir: &Path, program: &str, args: &[&str]) -> Result<(), String> {
    let status = Command::new(program)
        .args(args)
        .current_dir(dir)
        .status()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} {} failed: {status}", args.join(" ")))
    }
}

fn is_active(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", unit])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn which(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())
    })
}

fn yes(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unit belongs to a backend by its name and then a door, so two backends where one plus a dash
    /// begins the other cannot be told apart by any unit name. `mcp-imap-sync.socket` is either a door
    /// `sync` of `imap` or the bare door of `imap-sync`, and installing one would remove the other's
    /// units. The pair is refused when the backends are listed, which is long before that can happen.
    #[test]
    fn two_backends_cannot_be_named_so_one_looks_like_a_door_of_the_other() {
        let names = |all: &[&str]| all.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

        assert_eq!(
            clashing(&names(&["imap", "imap-sync"])),
            Some(("imap", "imap-sync"))
        );

        // A shared prefix without the dash is fine: `mcp-hello2.socket` cannot be read as a door of
        // `hello`, because a door is always joined with one.
        assert_eq!(clashing(&names(&["hello", "hello2"])), None);
        assert_eq!(clashing(&names(&["caldav", "demo", "hello", "imap"])), None);
        assert_eq!(clashing(&names(&[])), None);
    }

    /// Real output from `claude mcp list`, 2.1.238.
    const CLAUDE: &str = "\
Checking MCP server health...
playwright: http://localhost:8933/mcp (HTTP) - ✔ Connected
demo: /usr/bin/ncat -U /run/user/1000/mcp-demo.sock - ✔ Connected
demo-admin: /usr/bin/ncat -U /run/user/1000/mcp-demo-admin.sock - ✘ Failed to connect — -32601: this server speaks MCP 2026-07-28, which has no `initialize` handshake; call `server/discover` instead
";

    /// Real output from `opencode mcp list`, 1.18.19, with the colour left in.
    const OPENCODE: &str = "\
●  ✓ sessions \u{1b}[90mconnected
│      \u{1b}[90mhttp://127.0.0.1:8936/mcp
│
●  ✓ demo \u{1b}[90mconnected
│      \u{1b}[90m/usr/bin/ncat -U /run/user/1000/mcp-demo.sock
│
●  ✗ demo-admin \u{1b}[90mfailed
│      MCP error -32601: this server speaks MCP 2026-07-28, which has no `initialize` handshake; call `server/discover` instead
│      \u{1b}[90m/usr/bin/ncat -U /run/user/1000/mcp-demo-admin.sock
└  3 server(s)
";

    fn door(fd: &str, stem: &str) -> Door {
        Door {
            fd: fd.to_owned(),
            stem: stem.to_owned(),
            confirming: Vec::new(),
            description: format!("{stem} description"),
        }
    }

    /// `FileDescriptorName=` must be the door's own name, never the unit's. Set by hand that is a trap,
    /// and the daemon refuses to start when the two disagree, so generation is what settles it.
    #[test]
    fn a_generated_socket_pins_the_door_name_and_not_the_unit_name() {
        let unit = socket_unit("demo", &door("admin", "mcp-demo-admin"));
        assert!(unit.contains("FileDescriptorName=admin\n"), "{unit}");
        assert!(
            unit.contains("ListenStream=%t/mcp-demo-admin.sock\n"),
            "{unit}"
        );
        assert!(unit.contains("Service=mcp-demo.service\n"), "{unit}");
        assert!(
            unit.contains("Description=mcp-demo-admin description\n"),
            "{unit}"
        );

        // The bare door's descriptor is `main`, although its unit carries no suffix.
        let bare = socket_unit("demo", &door("main", "mcp-demo"));
        assert!(bare.contains("FileDescriptorName=main\n"), "{bare}");
        assert!(bare.contains("ListenStream=%t/mcp-demo.sock\n"), "{bare}");
    }

    /// The daemon is handed every socket or refuses to start, so `Requires=` must name them all.
    #[test]
    fn a_generated_service_requires_every_declared_door() {
        let doors = [door("main", "mcp-demo"), door("admin", "mcp-demo-admin")];
        let out = service_unit(
            "demo",
            &doors,
            "[Unit]\nDescription=demo MCP daemon\n\n[Service]\nExecStart=/x\n",
        )
        .expect("a [Unit] section");

        assert!(
            out.contains("Requires=mcp-demo.socket mcp-demo-admin.socket\n"),
            "{out}"
        );
        // The marker is the first line, which is what lets `installed_units` recognise this file as
        // ours and lets uninstall remove it.
        assert!(out.starts_with(GENERATED), "{out}");
        // Inserted into [Unit], and the rest of the unit is untouched.
        assert!(out.contains("\n[Unit]\n"), "{out}");
        assert!(out.contains("Description=demo MCP daemon\n"), "{out}");
        assert!(out.contains("[Service]\nExecStart=/x\n"), "{out}");
        assert!(
            out.find("Requires=").expect("a Requires")
                < out.find("[Service]").expect("a [Service]"),
            "Requires= belongs in [Unit]: {out}"
        );
    }

    #[test]
    fn a_service_with_no_unit_section_is_refused_rather_than_silently_left_alone() {
        assert!(service_unit("demo", &[door("main", "mcp-demo")], "[Service]\n").is_err());
    }

    /// Other MCP daemons share the `mcp-` prefix in the unit directory, several as symlinks into another
    /// repo. Uninstall names what it removes, so the match has to be exact.
    #[test]
    fn a_unit_of_a_backend_whose_name_starts_the_same_is_never_ours() {
        assert!(named_for("mcp-hello.socket", "hello"));
        assert!(named_for("mcp-hello-admin.socket", "hello"));
        assert!(named_for("mcp-hello.service", "hello"));

        assert!(!named_for("mcp-hello2.socket", "hello"));
        assert!(!named_for("mcp-hello2-admin.socket", "hello"));
        assert!(!named_for("mcp-other.socket", "hello"));
        assert!(!named_for("mcp-hello.socket", "demo"));
        assert!(!named_for("mcp-hello.txt", "hello"));
    }

    /// The name alone is not ownership. A `mcp-bridge-health.service` somebody else keeps here is
    /// named for a backend called `bridge` and is not ours. Only the marker `write_unit` puts on its
    /// first line settles it.
    #[test]
    fn a_unit_named_for_us_but_written_by_someone_else_is_not_ours() {
        assert!(named_for("mcp-bridge-health.service", "bridge"));
        assert!(named_for("mcp-signal.service", "signal"));

        let generated = socket_unit("bridge", &door("main", "mcp-bridge"));
        assert!(generated.starts_with(GENERATED), "{generated}");

        let theirs = "[Unit]\nDescription=someone else's daemon\n";
        assert!(!theirs.starts_with(GENERATED));
    }

    /// A comment naming the section is not the section. Splicing into one would leave the whole block,
    /// Requires= included, commented out, and the daemon would start with one door short.
    #[test]
    fn requires_goes_under_the_unit_header_and_never_into_a_comment_naming_it() {
        let doors = [door("main", "mcp-x"), door("admin", "mcp-x-admin")];
        let template = "# the [Unit] section below is this backend's own\n[Unit]\nDescription=x\n";
        let out = service_unit("x", &doors, template).expect("a [Unit] line");

        let at = out.find("Requires=").expect("a Requires");
        let header = out.find("\n[Unit]\n").expect("the real header");
        assert!(at > header, "Requires= landed in the comment: {out}");
    }

    #[test]
    fn a_claude_listing_is_read_per_door() {
        assert_eq!(read_claude(CLAUDE, "demo"), "connected");
        assert!(read_claude(CLAUDE, "demo-admin").starts_with("refused"));
        assert!(read_claude(CLAUDE, "demo-admin").contains("2026-07-28"));
        assert_eq!(read_claude(CLAUDE, "never-added"), "not listed");
    }

    /// `demo` is a prefix of `demo-admin`, and reading one as the other would report the wrong door.
    #[test]
    fn a_door_is_never_confused_with_one_whose_name_starts_the_same() {
        assert_eq!(read_opencode(&plain(OPENCODE), "demo"), "connected");
        assert!(read_opencode(&plain(OPENCODE), "demo-admin").starts_with("refused"));
    }

    #[test]
    fn an_opencode_listing_is_read_per_door() {
        let said = plain(OPENCODE);
        assert_eq!(read_opencode(&said, "sessions"), "connected");
        assert_eq!(read_opencode(&said, "never-added"), "not listed");

        // The reason must survive, and arrive without the box the listing is drawn in.
        let refused = read_opencode(&said, "demo-admin");
        assert!(refused.contains("2026-07-28"), "{refused}");
        assert!(!refused.contains('│'), "{refused}");
    }

    #[test]
    fn colour_is_stripped_without_eating_the_words() {
        assert_eq!(plain("\u{1b}[90mconnected\u{1b}[0m"), "connected");
        assert_eq!(plain("plain text"), "plain text");
    }

    /// The expectations are what make this a check and not a printout, so they are checked too.
    #[test]
    fn an_expectation_is_only_met_by_the_right_answer() {
        let check = |wanted, saw: &str| Check {
            era: "test",
            client: "test",
            door: "demo".to_owned(),
            wanted,
            saw: saw.to_owned(),
        };
        assert!(check("connects", "connected").ok());
        assert!(!check("connects", "refused - anything").ok());
        assert!(!check("connects", "not listed").ok());

        assert!(
            check(
                "refuses, naming our version",
                "refused - speaks MCP 2026-07-28"
            )
            .ok()
        );
        assert!(!check("refuses, naming our version", "refused - nope").ok());
        assert!(!check("refuses, naming our version", "connected").ok());
    }

    /// A backend that left the tree can still be installed, so uninstall must take its name. The
    /// shape check keeps a door name or a path from being read as a backend.
    #[test]
    fn uninstall_takes_a_backend_that_is_no_longer_in_the_tree() {
        let named = vec!["gone_from_the_tree".to_owned(), "imap".to_owned()];
        assert_eq!(
            pick_installed(&named, &["imap".to_owned()]),
            Ok(vec!["gone_from_the_tree".to_owned()])
        );
        for bad in ["imap-admin", "../imap", "", "Imap"] {
            assert!(pick_installed(&[bad.to_owned()], &[]).is_err(), "{bad}");
        }
    }

    /// A backend that the workspace does not list is a backend nothing builds. The members are named
    /// one by one, because a `mcps/*` glob would try to read `mcps/examples` as a crate, and
    /// excluding that directory would take the examples inside it along. So this is the check that
    /// nobody has to remember: every crate under `mcps/` is in the workspace.
    #[test]
    fn every_backend_is_a_workspace_member() {
        let manifest =
            fs::read_to_string(root().join("Cargo.toml")).expect("the workspace manifest");
        for name in backends() {
            assert!(
                manifest.contains(&format!("\"mcps/{name}\"")),
                "`mcps/{name}` is not listed in the workspace members, so nothing builds it"
            );
        }
        for name in examples() {
            assert!(
                manifest.contains("\"mcps/examples/*\"")
                    || manifest.contains(&format!("\"mcps/examples/{name}\"")),
                "`mcps/examples/{name}` is not listed in the workspace members"
            );
        }
    }
}
