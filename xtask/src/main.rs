//! All the install/uninstall/status chores live here as `cargo xtask <task>`, because the places
//! things go are not guessable and should not have to be remembered: the daemons sit in `libexec`,
//! off `PATH`; only the `.socket` units get enabled, never the service; and the Cockpit pages land
//! somewhere else entirely. `cargo xtask install` is the whole manual.
//!
//! The one invariant that keeps uninstall safe: every file name it touches is derived from a backend
//! **in this workspace**. It therefore can never hit `mcp-signal.service` or anything else that merely
//! shares the `mcp-` prefix, because there is no wildcard anywhere — every path is spelled out.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const USAGE: &str = "\
usage: cargo xtask <task> [backend...]

  install     [--no-ui] [backend...]   build, place everything, enable the sockets
  uninstall            [backend...]    reverse it, naming every file
  status                               what is installed, enabled and running

With no backend named, every backend in the workspace is meant.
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
    let named: Vec<String> = rest
        .iter()
        .filter(|a| !a.starts_with('-'))
        .cloned()
        .collect();

    let result = match task {
        "install" => install(&pick(&named), ui),
        "uninstall" => uninstall(&pick(&named)),
        "status" => status(&pick(&named)),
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

/// Where `mcpcat` and the daemons land. Deliberately not a `bin` dir: nothing here is for typing at
/// a prompt, and a daemon that sits on `PATH` is one tab-complete away from a second copy of itself.
fn libexec() -> PathBuf {
    home().join(".local/libexec/mcp")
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

// ---- tasks ---------------------------------------------------------------------------------------

fn install(chosen: &[String], ui: bool) -> Result<(), String> {
    run("cargo", &["build", "--release"])?;

    let target = root().join("target/release");
    fs::create_dir_all(libexec()).map_err(|e| format!("{}: {e}", libexec().display()))?;
    fs::create_dir_all(units()).map_err(|e| format!("{}: {e}", units().display()))?;

    // One front binary for them all — drop it beside the daemons it fronts.
    place(&target.join("mcpcat"), &libexec().join("mcpcat"), 0o755)?;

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

    // Bring the running state in line with the install — but never switch anything on. `try-restart`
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
    let mcpcat = libexec().join("mcpcat");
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
        remove(&libexec().join("mcpcat"));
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

/// Just the socket units — the ones that get enabled, and the ones a door is reached through.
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

/// Install a file by copying it to a scratch name next to the target and renaming over the target —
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
