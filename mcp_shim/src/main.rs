//! The one program an agent ever launches, for whatever backend it wants. An
//! MCP client speaks stdio or HTTP and nothing else, so a Unix socket is out
//! of its reach unless something relays — this shim is that relay, and it
//! refuses to be anything more.
//!
//! One binary serves every backend because it parses nothing. The client's
//! stdio framing is newline-delimited JSON-RPC and so is the daemon's socket,
//! so moving bytes between them needs no translation and no inspection:
//! whatever shows up on one side goes straight out the other.
//!
//! Starting the daemon is someone else's problem, and socket activation
//! handles it: the `.socket` unit holds the listen socket, the kernel queues
//! the connection, and systemd starts the service on first contact if it is
//! not up. The shim only ever runs `connect` — no spawning, no polling, no
//! timeout, no racing a daemon that is still coming up.
//!
//! Three properties are load-bearing; weaken one and the design quietly stops
//! holding:
//!
//! * No parsing means no way to corrupt, reorder or drop a message — and no
//!   flags at all. Which tools a connection may see is fixed by the socket it
//!   was accepted on, so a backend's every door is just another socket reached
//!   by name; `mcp_shim liebefechten-caption` is the whole mechanism.
//! * When the daemon dies mid-call there is no politeness the shim can fake,
//!   nor does it try: the socket ends, the process exits, stdout closes, and
//!   the agent's pending calls fail rather than hang. Inventing a nicer
//!   outcome would be lying to the client.
//! * stdout carries daemon bytes and only daemon bytes. One stray `println!`
//!   garbles the protocol stream; diagnostics belong on stderr, which the
//!   agent captures and ignores.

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

A backend can serve several doors, each its own socket and its own set of
tools. A door is reached by name like anything else: <backend>-<door>.

  mcp_shim botparty
  mcp_shim liebefechten-readonly
  mcp_shim liebefechten-admin
  mcp_shim /run/user/1000/mcp-botparty.sock
";

/// A whole reply usually fits in one read, because this equals the kernel's default pipe capacity.
const CHUNK: usize = 64 * 1024;

fn main() {
    let target = match parse(env::args().skip(1)) {
        Args::Run { target } => target,
        Args::Help => return print!("{USAGE}"),
        Args::Usage => {
            eprint!("{USAGE}");
            process::exit(2) // 2 is reserved for usage slips, kept apart from the 1 every later failure gets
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
            // More than one name, or any `-` flag, means the caller is confused — refuse instead of
            // second-guessing them.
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

    // One socket, two descriptors: `try_clone` points both threads at the same open connection, and
    // that shared state is exactly what lets the half-close below reach the daemon's read side.
    let upstream = daemon
        .try_clone()
        .map_err(|e| format!("cannot split the socket: {e}"))?;

    // Who hung up first — the agent, or the daemon under a live session? Setting this only on a clean
    // agent-side close is what lets the final exit code tell the two apart.
    let agent_left = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&agent_left);

    thread::spawn(move || {
        // Deliberately not `.lock()`: a `StdinLock` holds a `MutexGuard`, which is not `Send`, so it
        // could not move into this thread. Taking the per-call lock via `io::stdin()` is free at this
        // traffic level.
        match pump(io::stdin(), &upstream) {
            Ok(()) => flag.store(true, Ordering::Relaxed),
            Err((Half::Read, e)) => {
                flag.store(true, Ordering::Relaxed); // a broken stdin means only the agent is gone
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
        // Close only the write half: a reply already in flight must still get through. To the daemon,
        // EOF on our read side is "finish what you owe, then close" — never "abort this instant".
        let _ = upstream.shutdown(Shutdown::Write);
    });

    // This thread owns the daemon-to-stdout leg on purpose. The daemon closing ends the session, so
    // this process should end with it. The stdin thread is simply left inside `read` and killed
    // alongside — whatever chunk it had taken belonged to a request that is past answering.
    match pump(&daemon, io::stdout()) {
        Ok(()) => Ok(if agent_left.load(Ordering::Relaxed) {
            0
        } else {
            1
        }),
        // stdout gave out, so the agent is gone with it — exit clean regardless of the flag.
        Err((Half::Write, _)) => Ok(0),
        // The daemon vanished under a live session: status 1, no message — the client's own calls
        // already spell out the failure.
        Err((Half::Read, e)) if ended(&e) => Ok(1),
        Err((Half::Read, e)) => Err(format!("reading from the daemon: {e}")),
    }
}

/// Records whether `pump` died reading its source or writing its sink. Callers treat the two very
/// differently — one means a peer vanished, the other a sink broke — and both the error text and the
/// exit status depend on getting this half right.
enum Half {
    Read,
    Write,
}

/// Relay one stream to another: fill the buffer from `from`, hand it to `to`, repeat until EOF.
///
/// The per-chunk flush is a latency call, not tidiness. `Stdout` is a `LineWriter` that withholds
/// data until it sees a newline, so leaning on its implicit flush would make forwarding latency a
/// function of where a newline happened to land inside a chunk. Flushing here pins it to the instant
/// the bytes were read. And the buffer is on the heap (`vec!`) so its size has nothing to do with
/// whatever thread's stack happens to be running this.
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

/// A peer closing the connection is the everyday way a session ends — not an error worth logging.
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

/// A bare word names a backend (socket under `$XDG_RUNTIME_DIR`); a word containing `/` is taken as
/// an explicit path. With only one argument there are no precedence rules to get wrong. The runtime
/// dir is passed in rather than read here, keeping the function pure and unit tests free of env
/// fiddling.
fn resolve(target: &str, runtime_dir: Option<OsString>) -> Result<PathBuf, String> {
    if target.contains('/') {
        return Ok(PathBuf::from(target));
    }
    // Guessing /run/user/<uid> would be a lie three ways over: no XDG_RUNTIME_DIR means no login
    // session, that directory may not be mounted at all, and a wrong guess dies as "No such file or
    // directory", burying what actually went wrong. Better to refuse loudly.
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

/// Makes a failed `connect` readable at 2 a.m., appending the exact remedy for the two error kinds
/// an operator will actually meet.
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
    fn a_door_is_reached_by_name_like_any_other() {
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
