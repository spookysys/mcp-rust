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

/// Where the shim and the daemons land. Deliberately not a `bin` dir: nothing here is for typing at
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

    // One front binary for them all — drop the shim beside the backends it fronts.
    place(&target.join("mcp_shim"), &libexec().join("mcp_shim"), 0o755)?;

    for name in chosen {
        place(&target.join(name), &libexec().join(name), 0o755)?;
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
        run(
            "systemctl",
            &[
                "--user",
                "enable",
                "--now",
                &format!("mcp-{name}.socket"),
                &format!("mcp-{name}-admin.socket"),
            ],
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
    let shim = libexec().join("mcp_shim");
    for name in chosen {
        println!("  claude mcp add {name} -- {} {name}", shim.display());
        println!(
            "  claude mcp add {name}-admin -- {} {name}-admin   # adds the admin tools",
            shim.display()
        );
    }
    println!(
        "\nOpenCode: {{\"type\": \"local\", \"command\": [\"{}\", \"<backend>\"]}}",
        shim.display()
    );
    Ok(())
}

fn uninstall(chosen: &[String]) -> Result<(), String> {
    for name in chosen {
        // Already-absent units and files are fine: note it, skip it, keep removing the rest.
        let _ = Command::new("systemctl")
            .args([
                "--user",
                "disable",
                "--now",
                &format!("mcp-{name}.socket"),
                &format!("mcp-{name}-admin.socket"),
            ])
            .status();

        for unit in unit_files(name) {
            remove(&units().join(unit));
        }
        remove(&libexec().join(name));
        remove(&cockpit().join(name));
    }

    // The shim survives as long as any remaining backend still shuttles traffic through it.
    let left: Vec<String> = backends()
        .into_iter()
        .filter(|b| !chosen.contains(b))
        .filter(|b| libexec().join(b).exists())
        .collect();
    if left.is_empty() {
        remove(&libexec().join("mcp_shim"));
    } else {
        println!("kept mcp_shim: still used by {left:?}");
    }

    run("systemctl", &["--user", "daemon-reload"])
}

fn status(chosen: &[String]) -> Result<(), String> {
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_default();
    println!(
        "{:<16} {:<9} {:<8} {:<8} page",
        "backend", "installed", "sockets", "daemon"
    );
    for name in chosen {
        let installed = libexec().join(name).exists();
        let sockets = is_active(&format!("mcp-{name}.socket"))
            && is_active(&format!("mcp-{name}-admin.socket"));
        let daemon = is_active(&format!("mcp-{name}.service"));
        let page = cockpit().join(name).join("index.html").exists();
        let sock = Path::new(&runtime).join(format!("mcp-{name}.sock"));
        println!(
            "{name:<16} {:<9} {:<8} {:<8} {:<5}  {}",
            yes(installed),
            yes(sockets),
            yes(daemon),
            yes(page),
            if sock.exists() {
                sock.display().to_string()
            } else {
                "(no socket)".into()
            }
        );
    }
    Ok(())
}

// ---- plumbing ------------------------------------------------------------------------------------

fn unit_files(name: &str) -> [String; 3] {
    [
        format!("mcp-{name}.socket"),
        format!("mcp-{name}-admin.socket"),
        format!("mcp-{name}.service"),
    ]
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
