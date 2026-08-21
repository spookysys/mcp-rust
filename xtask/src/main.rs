//! The install, uninstall, status, and verify chores, as `cargo xtask <task>`.
//!
//! The places things go are not guessable, so they live here instead of in your memory: a daemon goes in
//! `~/.local/libexec/mcp`, off `PATH`; only the `.socket` units are enabled, never the service; and the
//! Cockpit pages go somewhere else again. `cargo xtask install` is the whole procedure.
//!
//! One rule keeps uninstall safe: every filename it touches comes from a backend in this workspace, and
//! there is no wildcard anywhere. So it can never remove a unit belonging to some other `mcp-` daemon on
//! the machine.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

const USAGE: &str = "\
usage: cargo xtask <task> [backend...]

  install     [--no-ui] [--modern] [backend...]
                                       build, place everything, enable the sockets
  uninstall            [backend...]    reverse it, naming every file
  status                               what is installed, enabled and running
  verify               [backend...]    install each build in turn and ask the real clients

With no backend named, every backend in the workspace is meant.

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
    let named: Vec<String> = rest
        .iter()
        .filter(|a| !a.starts_with('-'))
        .cloned()
        .collect();

    let result = match task {
        "install" => install(&pick(&named), ui, modern),
        "uninstall" => uninstall(&pick(&named)),
        "status" => status(&pick(&named)),
        "verify" => verify(&pick(&named)),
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

/// Where `mcpcat` goes, which is a `bin` dir. It is the one thing here a person types, so it belongs on
/// `PATH`.
fn bin() -> PathBuf {
    match std::env::var_os("XDG_BIN_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => home().join(".local/bin"),
    }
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

/// The backend names: every subdirectory of `mcps/` that has a `Cargo.toml`, minus the shared `libs`
/// crate, sorted.
fn backends() -> Vec<String> {
    let mut found: Vec<String> = fs::read_dir(root().join("mcps"))
        .expect("mcps/")
        .filter_map(Result::ok)
        .filter(|e| e.path().join("Cargo.toml").exists())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name != "libs")
        .collect();
    found.sort();
    found
}

/// The backends a task acts on: the ones named on the command line, or all of them when none is named.
/// A name that is not a backend stops the task.
fn pick(named: &[String]) -> Vec<String> {
    if named.is_empty() {
        return backends();
    }
    let all = backends();
    for name in named {
        assert!(all.contains(name), "no such backend: {name} (have {all:?})");
    }
    named.to_vec()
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

    let target = root().join("target/release");
    fs::create_dir_all(libexec()).map_err(|e| format!("{}: {e}", libexec().display()))?;
    fs::create_dir_all(units()).map_err(|e| format!("{}: {e}", units().display()))?;

    fs::create_dir_all(bin()).map_err(|e| format!("{}: {e}", bin().display()))?;
    place(&target.join("mcpcat"), &bin().join("mcpcat"), 0o755)?;
    // An older install put mcpcat beside the daemons. Remove that copy, so `mcpcat` names one file.
    let _ = fs::remove_file(libexec().join("mcpcat"));

    for name in chosen {
        // The daemon binary carries a `d`, so the install dir shows which files are daemons and which is
        // `mcpcat`. The package keeps the plain name.
        let daemon = format!("{name}d");
        place(&target.join(&daemon), &libexec().join(&daemon), 0o755)?;
        for unit in unit_files(name) {
            place(
                &root().join(format!("mcps/{name}/deploy/{unit}")),
                &units().join(&unit),
                0o644,
            )?;
        }
    }

    run("systemctl", &["--user", "daemon-reload"])?;
    for name in chosen {
        // Enable the sockets, not the service: the first connection starts the daemon, and it may exit
        // when idle with nothing lost.
        let mut args = vec!["--user".to_owned(), "enable".to_owned(), "--now".to_owned()];
        args.extend(socket_units(name));
        run(
            "systemctl",
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        )?;
    }

    // Bring the running daemons onto the fresh binaries, but start nothing that was not already running.
    // `try-restart` only touches active units, so a daemon you stopped stays stopped. It does discard a
    // daemon's in-memory state, which is fine for now, since nothing persists it yet.
    for name in chosen {
        let _ = Command::new("systemctl")
            .args(["--user", "try-restart", &format!("mcp-{name}.service")])
            .status();
    }

    if ui {
        match which("bun") {
            Some(_) => run_in(&root().join("ui"), "bun", &["run", "build.ts"])?,
            None => println!("(no bun on PATH, so the Cockpit pages were skipped)"),
        }
    }

    println!("\nRegister with an agent:\n");
    let mcpcat = bin().join("mcpcat");
    for name in chosen {
        // One line per door, because each door is its own MCP. Register against the door an agent should
        // have, not all of them.
        for unit in socket_units(name) {
            let target = match door_of(name, &unit) {
                Some(door) => format!("{name}-{door}"),
                None => name.clone(),
            };
            println!("  claude mcp add {target} -- {} {target}", mcpcat.display());
        }
    }
    println!(
        "\nOpenCode: {{\"type\": \"local\", \"command\": [\"{}\", \"<backend-door>\"]}}",
        mcpcat.display()
    );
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
        answering(chosen)?;
        ask_claude(chosen, era, &mut checks);
        ask_opencode(chosen, era, &mut checks);
    }

    println!("\n----- restoring the default build -----");
    install(chosen, false, false)?;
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

/// Every door of every chosen backend, by the name `mcpcat` dials.
fn targets(chosen: &[String]) -> Vec<String> {
    let mut all = Vec::new();
    for name in chosen {
        for unit in socket_units(name) {
            all.push(match door_of(name, &unit) {
                Some(door) => format!("{name}-{door}"),
                None => name.clone(),
            });
        }
    }
    all
}

/// Wait until every door answers a request.
///
/// Liveness is a protocol round trip, never "the process is running". Any reply counts, including a
/// refusal: the two builds disagree about what a bare `ping` means, and either answer proves a daemon is
/// on the other end of the socket.
fn answering(chosen: &[String]) -> Result<(), String> {
    for target in targets(chosen) {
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

/// Send one `ping` through `mcpcat` and return the reply. Dropping the stdin handle closes the write
/// half, which is how `mcpcat` learns there is no more input.
fn round_trip(target: &str) -> Result<String, String> {
    let mut child = Command::new(bin().join("mcpcat"))
        .arg(target)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run mcpcat: {e}"))?;

    child
        .stdin
        .take()
        .ok_or("no stdin")?
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":{}}\n")
        .map_err(|e| e.to_string())?;

    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let reply = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    match reply.is_empty() {
        true => Err("no reply".to_owned()),
        false => Ok(reply),
    }
}

/// Register every door with Claude Code in a scratch directory, ask it to list them, then remove them
/// again.
fn ask_claude(chosen: &[String], era: Era, checks: &mut Vec<Check>) {
    let Some(claude) = which("claude") else {
        println!("  claude: not installed, skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("mcp-verify-{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    let mcpcat = bin().join("mcpcat");
    let doors = targets(chosen);

    for door in &doors {
        let _ = Command::new(&claude)
            .current_dir(&dir)
            .args(["mcp", "add", door, "--scope", "local", "--"])
            .arg(&mcpcat)
            .arg(door)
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

    for door in &doors {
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
            wanted: match era {
                Era::Legacy => "connects",
                Era::Modern => "connects",
            },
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

/// Ask OpenCode about the doors it already has registered. Its servers live in the user's own config, so
/// this reads and never writes: a door nobody registered is reported as such and skipped.
fn ask_opencode(chosen: &[String], era: Era, checks: &mut Vec<Check>) {
    let Some(opencode) = which("opencode") else {
        println!("  opencode: not installed, skipping");
        return;
    };
    let said = match Command::new(&opencode).args(["mcp", "list"]).output() {
        Ok(out) => plain(&String::from_utf8_lossy(&out.stdout)),
        Err(e) => format!("cannot run opencode: {e}"),
    };

    for door in targets(chosen) {
        let saw = read_opencode(&said, &door);
        if saw == "not registered" {
            println!("  opencode: {door} is not in your configuration, skipping");
            continue;
        }
        checks.push(Check {
            era: era.label(),
            client: "opencode",
            door,
            // OpenCode speaks only the older protocol, so a modern build must turn it away, and the
            // refusal has to name the version or the person reading it learns nothing.
            wanted: match era {
                Era::Legacy => "connects",
                Era::Modern => "refuses, naming our version",
            },
            saw,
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
    "not registered".to_owned()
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

/// Reverse an install: disable and remove the sockets and units, remove the daemon and its page, and
/// remove `mcpcat` once no backend still needs it. Every name comes from this workspace, so nothing here
/// can touch another `mcp-` daemon.
fn uninstall(chosen: &[String]) -> Result<(), String> {
    for name in chosen {
        let mut args = vec![
            "--user".to_owned(),
            "disable".to_owned(),
            "--now".to_owned(),
        ];
        args.extend(socket_units(name));
        let _ = Command::new("systemctl").args(&args).status();

        for unit in unit_files(name) {
            remove(&units().join(unit));
        }
        remove(&libexec().join(format!("{name}d")));
        remove(&cockpit().join(name));
    }

    // Keep `mcpcat` while any other installed backend still dials through it.
    let left: Vec<String> = backends()
        .into_iter()
        .filter(|b| !chosen.contains(b))
        .filter(|b| libexec().join(format!("{b}d")).exists())
        .collect();
    if left.is_empty() {
        remove(&bin().join("mcpcat"));
    } else {
        println!("kept mcpcat: still used by {left:?}");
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
        let units = socket_units(name);
        // Every door must be up. The daemon refuses to start unless it is handed all of them, so a
        // partial set is not "half working" - report it as not up.
        let sockets = !units.is_empty() && units.iter().all(|u| is_active(u));
        let daemon = is_active(&format!("mcp-{name}.service"));
        let page = cockpit().join(name).join("index.html").exists();

        // A door is listed by name, with `!` when its socket file is missing.
        let doors: Vec<String> = units
            .iter()
            .map(|unit| {
                let stem = unit.trim_end_matches(".socket");
                let door = door_of(name, unit).unwrap_or_else(|| "(bare)".to_owned());
                let there = Path::new(&runtime).join(format!("{stem}.sock")).exists();
                format!("{door}{}", if there { "" } else { "!" })
            })
            .collect();

        println!(
            "{name:<16} {:<9} {:<8} {:<8} {:<5} {}",
            yes(installed),
            yes(sockets),
            yes(daemon),
            yes(page),
            if doors.is_empty() {
                "(none)".to_owned()
            } else {
                doors.join(", ")
            }
        );
    }
    println!("\n`!` marks a door whose socket file is not present.");
    Ok(())
}

// ---- plumbing -------------------------------------------------------------------------------------

/// Every unit a backend ships, read from its own `deploy/` directory.
///
/// Reading them from the workspace, rather than spelling them out, lets a backend grow doors without this
/// code changing. It is also the invariant that keeps uninstall safe: these names come from a directory
/// in this workspace, so nothing here can ever name a unit belonging to another `mcp-` daemon.
fn unit_files(name: &str) -> Vec<String> {
    let dir = root().join(format!("mcps/{name}/deploy"));
    let mut found: Vec<String> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|f| f.ends_with(".socket") || f.ends_with(".service"))
        .collect();
    found.sort();
    found
}

/// Just the `.socket` units: the ones that get enabled, and the ones a door is reached through.
fn socket_units(name: &str) -> Vec<String> {
    unit_files(name)
        .into_iter()
        .filter(|f| f.ends_with(".socket"))
        .collect()
}

/// The door behind a socket unit: `mcp-demo-admin.socket` is `Some("admin")`, and the bare
/// `mcp-demo.socket` is `None`.
fn door_of(name: &str, unit: &str) -> Option<String> {
    unit.strip_suffix(".socket")?
        .strip_prefix(&format!("mcp-{name}"))?
        .strip_prefix('-')
        .map(str::to_owned)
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

    /// Real output from `claude mcp list`, 2.1.238.
    const CLAUDE: &str = "\
Checking MCP server health...
playwright: http://localhost:8933/mcp (HTTP) - ✔ Connected
demo: /home/you/.local/bin/mcpcat demo - ✔ Connected
demo-admin: /home/you/.local/bin/mcpcat demo-admin - ✘ Failed to connect — -32601: this server speaks MCP 2026-07-28, which has no `initialize` handshake; call `server/discover` instead
";

    /// Real output from `opencode mcp list`, 1.18.19, with the colour left in.
    const OPENCODE: &str = "\
●  ✓ sessions \u{1b}[90mconnected
│      \u{1b}[90mhttp://127.0.0.1:8936/mcp
│
●  ✓ demo \u{1b}[90mconnected
│      \u{1b}[90m/home/you/.local/bin/mcpcat demo
│
●  ✗ demo-admin \u{1b}[90mfailed
│      MCP error -32601: this server speaks MCP 2026-07-28, which has no `initialize` handshake; call `server/discover` instead
│      \u{1b}[90m/home/you/.local/bin/mcpcat demo-admin
└  3 server(s)
";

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
        assert_eq!(read_opencode(&said, "never-added"), "not registered");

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
}
