//! `mcp_shim` — the one binary an agent spawns, whichever backend it wants.
//!
//! An MCP client speaks stdio or HTTP and nothing else, so this is the only way to reach a per-user
//! daemon over a Unix socket. It is deliberately *empty*: MCP's stdio framing is newline-delimited
//! JSON-RPC and so is the socket's, so there is nothing to translate. Bytes in, bytes out, both
//! directions, never a look inside — which is why one binary serves every backend.
//!
//! Lifecycle belongs to systemd socket activation: the `.socket` unit listens, the kernel queues our
//! connection, and systemd starts the service if it is not running. Hence no spawning, no polling, no
//! timeout and no start-up race here — only `connect`.
//!
//! Two things worth knowing before "improving" this:
//!
//! * It cannot corrupt, reorder or drop a message, because it never parses one — and it has no flags,
//!   because which tools a connection may see is decided by *which socket* it reaches. The admin
//!   surface is a different socket, so `mcp_shim liebefechten-admin` is the whole mechanism.
//! * It cannot invent a polite error when the daemon dies mid-call, and does not try: the socket ends,
//!   we exit, our stdout closes, and the client fails its pending calls rather than hanging. Faking a
//!   nicer answer would be lying to the agent.
//! * Nothing may ever reach stdout but daemon bytes. One stray `println!` corrupts the stream.
//!   Diagnostics go to stderr, which the agent captures and ignores.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{env, process, thread};

const USAGE: &str = "\
usage: mcp_shim <backend|socket-path>

Pipes an MCP client's stdio to a per-user backend daemon over a Unix socket.
An argument containing '/' is used as the socket path; anything else names a
backend, whose socket is $XDG_RUNTIME_DIR/mcp-<backend>.sock.

A backend's admin surface — live stats, account changes — is a socket of its
own, so it is reached by name like any other: <backend>-admin.

  mcp_shim botparty
  mcp_shim liebefechten-admin
  mcp_shim /run/user/1000/mcp-botparty.sock
";

/// Matches Linux's default pipe capacity, so a whole reply usually moves in one read.
const CHUNK: usize = 64 * 1024;

fn main() {
    let target = match parse(env::args().skip(1)) {
        Args::Run { target } => target,
        Args::Help => return print!("{USAGE}"),
        Args::Usage => {
            eprint!("{USAGE}");
            process::exit(2) // a usage error, distinct from anything that goes wrong later
        }
    };

    let sock = resolve(&target, env::var_os("XDG_RUNTIME_DIR")).unwrap_or_else(|msg| die(&msg));
    match splice(&sock) {
        Ok(code) => process::exit(code),
        Err(msg) => die(&msg),
    }
}

enum Args {
    Run { target: String },
    Help,
    Usage,
}

fn parse(args: impl Iterator<Item = String>) -> Args {
    let mut target = None;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return Args::Help,
            // A second positional, or an unknown flag, is a mistake worth refusing rather than
            // guessing at.
            _ if target.is_some() || arg.starts_with('-') => return Args::Usage,
            _ => target = Some(arg),
        }
    }
    match target {
        Some(target) => Args::Run { target },
        None => Args::Usage,
    }
}

fn splice(sock: &Path) -> Result<i32, String> {
    let daemon = UnixStream::connect(sock).map_err(|e| unreachable(sock, &e))?;

    // `try_clone` shares the socket rather than duplicating it, so the half-close below is visible to
    // the reader on the other handle.
    let upstream = daemon
        .try_clone()
        .map_err(|e| format!("cannot split the socket: {e}"))?;

    // Set when the agent lets go of us first — the difference between a normal end of session and a
    // daemon that vanished underneath a live one, which is worth an honest exit code a week later.
    let agent_left = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&agent_left);

    thread::spawn(move || {
        // `io::stdin()`, not `.lock()`: `StdinLock` holds a `MutexGuard` and is not `Send`. The
        // per-call lock costs nothing at this traffic.
        match pump(io::stdin(), &upstream) {
            Ok(()) => flag.store(true, Ordering::Relaxed),
            Err((Half::Read, e)) => {
                flag.store(true, Ordering::Relaxed); // our stdin broke: the agent is gone
                if !ended(&e) {
                    eprintln!("mcp_shim: reading stdin: {e}");
                }
            }
            Err((Half::Write, e)) => {
                if !ended(&e) {
                    eprintln!("mcp_shim: writing to the daemon: {e}");
                }
            }
        }
        // Say the session is over, but leave the read half open so a reply already in flight still
        // arrives. The daemon's side of that bargain: EOF on read means "finish what you owe, then
        // close", never "abort now".
        let _ = upstream.shutdown(Shutdown::Write);
    });

    // Downstream runs on this thread on purpose: when the daemon closes, the session is over and this
    // process should end. The stdin thread is left blocked in `read` and dies with us — a chunk read
    // but not forwarded belonged to a request that can no longer be answered anyway.
    match pump(&daemon, io::stdout()) {
        Ok(()) => Ok(if agent_left.load(Ordering::Relaxed) {
            0
        } else {
            1
        }),
        // Our stdout is gone, so the agent is too, whatever the flag has managed to record by now.
        Err((Half::Write, _)) => Ok(0),
        // The daemon dropped us mid-session. Nothing to report; the client will say so itself.
        Err((Half::Read, e)) if ended(&e) => Ok(1),
        Err((Half::Read, e)) => Err(format!("reading from the daemon: {e}")),
    }
}

/// Which side of a `pump` failed. The caller knows what each side is, and both the exit code and the
/// wording depend on getting this right.
enum Half {
    Read,
    Write,
}

/// Move bytes one way until the source ends.
///
/// Unbuffered and flushed per chunk on purpose: a reply has to reach the other side the moment it is
/// read, and `Stdout` is a `LineWriter`, so leaving the flush implicit would make latency depend on
/// where newlines fall against a chunk boundary. The buffer is on the heap so it stays independent of
/// any thread's stack size.
fn pump(mut from: impl Read, mut to: impl Write) -> Result<(), (Half, io::Error)> {
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return to.flush().map_err(|e| (Half::Write, e)),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err((Half::Read, e)),
        };
        to.write_all(&buf[..n])
            .and_then(|()| to.flush())
            .map_err(|e| (Half::Write, e))?;
    }
}

/// The other end going away is an ordinary end of session, not something to report.
fn ended(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof
    )
}

fn die(msg: &str) -> ! {
    eprintln!("mcp_shim: {msg}");
    process::exit(1)
}

/// The socket to talk to: a name, or a path if it looks like one. One argument, so no precedence rules.
/// Kept pure — the runtime dir is passed in — so it can be tested without touching the environment.
fn resolve(target: &str, runtime_dir: Option<OsString>) -> Result<PathBuf, String> {
    if target.contains('/') {
        return Ok(PathBuf::from(target));
    }
    // No guessing at /run/user/<uid>: without XDG_RUNTIME_DIR we are outside a login session, that
    // directory may not even be mounted, and a wrong path fails as "No such file or directory" — which
    // hides the real diagnosis.
    runtime_dir
        .map(|dir| PathBuf::from(dir).join(format!("mcp-{target}.sock")))
        .ok_or_else(|| {
            format!(
                "XDG_RUNTIME_DIR is not set, so there is no per-user runtime directory to look in — \
                 usually this means we are not inside a login session. Pass the socket path instead: \
                 mcp_shim /run/user/<uid>/mcp-{target}.sock"
            )
        })
}

/// Turn a failed `connect` into something worth reading at 2 a.m.
fn unreachable(sock: &Path, e: &io::Error) -> String {
    let head = format!("cannot reach the daemon at {}: {e}", sock.display());
    match e.kind() {
        io::ErrorKind::NotFound => format!(
            "{head}\n  Nothing is listening there. Enable the backend's socket unit \
             (`systemctl --user enable --now mcp-<backend>.socket`), or run the daemon by hand."
        ),
        io::ErrorKind::ConnectionRefused => format!(
            "{head}\n  The socket exists but nothing is accepting on it. A unit that has failed too \
             often stays latched until `systemctl --user reset-failed`."
        ),
        _ => head,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Args {
        parse(list.iter().map(|s| s.to_string()))
    }

    #[test]
    fn a_slash_means_a_path() {
        let got = resolve("/tmp/t/x.sock", None).unwrap();
        assert_eq!(got, PathBuf::from("/tmp/t/x.sock"));
    }

    #[test]
    fn a_bare_name_means_the_runtime_dir() {
        let got = resolve("botparty", Some("/run/user/1000".into())).unwrap();
        assert_eq!(got, PathBuf::from("/run/user/1000/mcp-botparty.sock"));
    }

    #[test]
    fn a_name_without_a_runtime_dir_explains_itself() {
        let err = resolve("botparty", None).unwrap_err();
        assert!(err.contains("XDG_RUNTIME_DIR"), "{err}");
        assert!(err.contains("mcp-botparty.sock"), "{err}");
    }

    #[test]
    fn one_name_is_all_it_takes() {
        match args(&["botparty"]) {
            Args::Run { target } => assert_eq!(target, "botparty"),
            _ => panic!("should have parsed"),
        }
    }

    #[test]
    fn the_admin_surface_is_reached_by_name_like_any_other() {
        let got = resolve("liebefechten-admin", Some("/run/user/1000".into())).unwrap();
        assert_eq!(
            got,
            PathBuf::from("/run/user/1000/mcp-liebefechten-admin.sock")
        );
    }

    #[test]
    fn a_missing_name_a_flag_or_a_second_name_is_a_usage_error() {
        for list in [vec![], vec!["--admin", "botparty"], vec!["a", "b"]] {
            assert!(
                matches!(args(&list), Args::Usage),
                "should have refused {list:?}"
            );
        }
    }
}
