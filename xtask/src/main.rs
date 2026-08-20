//! All the install/uninstall/status chores live here as `cargo xtask <task>`, because the places
//! things go are not guessable and should not have to be remembered: the daemons sit in `libexec`,
//! off `PATH`; only the `.socket` units get enabled, never the service; and the Cockpit pages land
//! somewhere else entirely. `cargo xtask install` is the whole manual.
//!
//! The one invariant that keeps uninstall safe: every file name it touches is derived from a backend
//! **in this workspace**. It therefore can never hit `mcp-signal.service` or anything else that merely
//! shares the `mcp-` prefix, because there is no wildcard anywhere - every path is spelled out.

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

// ---- where things go -----------------------------------------------------------------------------

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").expect("HOME"))
}

/// Where the daemons land. Deliberately not a `bin` dir: nothing here is for typing at a prompt, and a
/// daemon that sits on `PATH` is one tab-complete away from a second copy of itself.
fn libexec() -> PathBuf {
    home().join(".local/libexec/mcp")
}

/// Where `mcpcat` lands, which *is* a `bin` dir.
///
/// It is the one thing here a person types: dialling a door by hand is how you examine a daemon, and
/// `mcpcat demo` beats pasting an absolute path every time. The daemons stay out of `PATH`, because
/// nobody starts one by hand.
///
/// An agent registration still names it in full. An agent started from a desktop session may have
/// almost no `PATH`, so the absolute path is the one that always works.
fn bin() -> PathBuf {
    match std::env::var_os("XDG_BIN_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => home().join(".local/bin"),
    }
}

fn units() -> PathBuf {
    home().join(".config/systemd/user")
}

fn cockpit() -> PathBuf {
    match std::env::var_os("XDG_DATA_HOME") {
        Some(dir) => PathBuf::from(dir).join("cockpit"),
        None => home().join(".local/share/cockpit"),
    }
}

fn root() -> PathBuf {
    // This crate is a subdirectory of the workspace, so the root sits one level up.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

/// Discovers all backends: sorted names of the `mcps/` subdirectories that carry a `Cargo.toml`,
/// minus the shared `libs` crate.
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

/// Which protocol a build serves.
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

/// What one client made of one door on one build.
struct Check {
    era: &'static str,
    client: &'static str,
    door: String,
    wanted: &'static str,
    saw: String,
}

impl Check {
    fn ok(&self) -> bool {
        match self.wanted {
            "connects" => self.saw.starts_with("connected"),
            // The refusal is the feature: a client that cannot move forward must be told which
            // version this server does speak, because that message is all it can show a person.
            "refuses, naming our version" => {
                self.saw.starts_with("refused") && self.saw.contains("2026-07-28")
            }
            _ => false,
        }
    }
}

// ---- tasks ---------------------------------------------------------------------------------------

fn install(chosen: &[String], ui: bool, modern: bool) -> Result<(), String> {
    // Which protocol a daemon serves is decided here and cannot be changed afterwards, so the choice
    // is named out loud. A daemon built for the wrong era looks exactly like a working one until an
    // agent fails to connect, which is the kind of quiet fault this project refuses everywhere else.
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

    // One front binary for them all, and the only one a person types.
    fs::create_dir_all(bin()).map_err(|e| format!("{}: {e}", bin().display()))?;
    place(&target.join("mcpcat"), &bin().join("mcpcat"), 0o755)?;
    // Older installs put it beside the daemons. Clear that copy so `mcpcat` cannot mean two files.
    let _ = fs::remove_file(libexec().join("mcpcat"));

    for name in chosen {
        // The daemon carries a `d`, so the directory says which files are daemons and which is the
        // one you dial. The package keeps the plain name; only the executable is `<name>d`.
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
        // Socket units get enabled, services do not: the daemon wakes on the first connection and may
        // exit when idle without anything being lost.
        let mut args = vec!["--user".to_owned(), "enable".to_owned(), "--now".to_owned()];
        args.extend(socket_units(name));
        run(
            "systemctl",
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        )?;
    }

    // Bring the running state in line with the install - but never switch anything on. `try-restart`
    // only acts on units that are already active, so a daemon the user deliberately stopped stays
    // stopped. It does discard a daemon's in-memory state; that is the right outcome for now, since
    // nothing persists it yet.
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
        // One line per door, because each door is its own MCP: register against the one that agent
        // should have, not against all of them.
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
/// The test suite drives the daemon with a client of our own, which proves the two builds behave the
/// same but says nothing about what a third-party client does with the bytes. That gap is where the
/// real faults have been: a missing caching field that only Claude Code noticed, and a client release
/// that stopped probing. This closes the cheap half of it.
///
/// Only the checks that need no model are here - connect, handshake, list. Calling a tool and reading
/// a resource stay manual, because they cost tokens and are not deterministic.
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
/// refusal: the two builds disagree about what a bare `ping` means, and either answer proves there is
/// a daemon on the other end of the socket that `mcpcat` really reaches.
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

fn round_trip(target: &str) -> Result<String, String> {
    let mut child = Command::new(bin().join("mcpcat"))
        .arg(target)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run mcpcat: {e}"))?;

    // Dropping the handle closes the write half, which is how `mcpcat` learns there is no more input.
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

/// Register every door with Claude Code in a scratch directory, ask it, then take them away again.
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
    // The newer protocol is behind this in Claude Code 2.1.238: without it the client sends
    // `initialize` and never probes, so it cannot reach a modern build at all. Against the older build
    // it is left unset on purpose, because that is what somebody gets without knowing about the flag.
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

fn read_claude(said: &str, door: &str) -> String {
    let Some(line) = said.lines().find(|l| l.starts_with(&format!("{door}: "))) else {
        return "not listed".to_owned();
    };
    match line.contains("Connected") {
        true => "connected".to_owned(),
        false => format!("refused - {}", tail(line)),
    }
}

/// Ask OpenCode about what it already has registered. Its servers live in the user's own
/// configuration, so this reads and never writes: a door nobody registered is reported as such.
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
            // OpenCode speaks only the older protocol, so a modern build must turn it away - and the
            // refusal has to name the version, or the person reading it learns nothing.
            wanted: match era {
                Era::Legacy => "connects",
                Era::Modern => "refuses, naming our version",
            },
            saw,
        });
    }
}

fn read_opencode(said: &str, door: &str) -> String {
    let mut lines = said.lines().peekable();
    while let Some(line) = lines.next() {
        let word: Vec<&str> = line.split_whitespace().collect();
        // `●  ✓ demo connected`, once the colour has been stripped out.
        if word.len() >= 3 && word[2] == door && (word[1] == "✓" || word[1] == "✗") {
            if word[1] == "✓" {
                return "connected".to_owned();
            }
            // The reason sits on the next line, behind the box drawing the listing is made of.
            let why = lines
                .peek()
                .map(|l| l.trim_matches(|c: char| c.is_whitespace() || c == '│'))
                .unwrap_or("");
            return format!("refused - {why}");
        }
    }
    "not registered".to_owned()
}

/// The last readable part of a line, for a message that has a path or a marker in front of it.
///
/// The separator is an em dash because Claude Code writes one. It is the only em dash in this tree,
/// and it is here as data rather than as prose: change it and the reason stops being read.
fn tail(line: &str) -> String {
    line.rsplit("\u{2014} ")
        .next()
        .unwrap_or(line)
        .trim()
        .to_owned()
}

/// Drop the colour codes, so a status line can be read as words.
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

fn uninstall(chosen: &[String]) -> Result<(), String> {
    for name in chosen {
        // Already-absent units and files are fine: note it, skip it, keep removing the rest.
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

    // `mcpcat` survives as long as any remaining backend still shuttles traffic through it.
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

fn status(chosen: &[String]) -> Result<(), String> {
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_default();
    println!(
        "{:<16} {:<9} {:<8} {:<8} {:<5} doors",
        "backend", "installed", "sockets", "daemon", "page"
    );
    for name in chosen {
        let installed = libexec().join(format!("{name}d")).exists();
        let units = socket_units(name);
        // Every door must be up. One dead socket is the whole daemon refusing to start, so reporting
        // a partial set as healthy would be the exact lie this column exists to prevent.
        let sockets = !units.is_empty() && units.iter().all(|u| is_active(u));
        let daemon = is_active(&format!("mcp-{name}.service"));
        let page = cockpit().join(name).join("index.html").exists();

        // A door is listed by name, with a mark when its socket file is actually there.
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

// ---- plumbing ------------------------------------------------------------------------------------

/// Every unit a backend ships, read from its own `deploy/` directory.
///
/// Enumerated rather than spelled out because the number of doors is the backend's business, not
/// ours. The invariant that keeps uninstall safe is untouched: these names come from a directory
/// **in this workspace**, so nothing here can ever name a unit belonging to some other `mcp-` daemon
/// on the machine, and there is still no wildcard pointed at `~/.config/systemd/user/`.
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

/// Just the socket units - the ones that get enabled, and the ones a door is reached through.
fn socket_units(name: &str) -> Vec<String> {
    unit_files(name)
        .into_iter()
        .filter(|f| f.ends_with(".socket"))
        .collect()
}

/// The door behind a socket unit: `mcp-botparty-admin.socket` is `Some("admin")`, and the bare
/// `mcp-botparty.socket` is `None`.
fn door_of(name: &str, unit: &str) -> Option<String> {
    unit.strip_suffix(".socket")?
        .strip_prefix(&format!("mcp-{name}"))?
        .strip_prefix('-')
        .map(str::to_owned)
}

/// Install a file by copying it to a scratch name next to the target and renaming over the target -
/// never by writing the destination directly.
///
/// Direct overwrite is not merely riskier, it often cannot work at all: writing over a *running*
/// binary fails with `ETXTBSY`. Rename sidesteps that, since it only unlinks a directory entry and
/// leaves the process holding the inode alone. It is also atomic, so an interrupted install can never
/// strand a half-written file in the target slot.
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

    /// The expectations are what make this a check rather than a printout, so they are asserted too.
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

        // A refusal only counts if it says which version the server does speak. That message is all a
        // client of the older era can show a person, so an empty one is a failure.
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
