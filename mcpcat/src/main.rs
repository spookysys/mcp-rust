//! `mcpcat` connects an MCP client to a daemon that listens on a Unix socket.
//!
//! It does the same work as `ncat -U <socket>`, but it is smaller. Use it when a client can start a
//! program but cannot open a socket.
//!
//! # Why this program is necessary
//!
//! The MCP specification has two standard transports: stdio and Streamable HTTP. The specification
//! also says that the stdio message format operates without changes over a Unix socket:
//!
//! > The wire format (one newline-delimited JSON-RPC message per line over a reliable bidirectional
//! > byte stream) works unchanged over Unix domain sockets, TCP connections, or any similar channel.
//!
//! A Unix socket is thus a permitted transport, but it is a custom transport. A client can support
//! one, and no client that this project uses does. This program supplies the missing part. When a
//! client can open a Unix socket, delete this program.
//!
//! # Why not `ncat` or `socat`
//!
//! Both programs do this work correctly. `ncat -U <socket>` needs no options. `socat` needs the
//! `-t60` option, because `socat` closes the connection 0.5 seconds after the input ends. A tool
//! that operates for more time than that loses its result. Do not use the `ncat --no-shutdown`
//! option: `ncat` then does not close the write half, the daemon does not see the end of the input,
//! and the client stops.
//!
//! This program is smaller than both. These are the measured values for one session:
//!
//! | program | PSS | libraries |
//! |---|---|---|
//! | `mcpcat` | 0.6 MB | 4 |
//! | `socat -t60` | 1.3 MB | 8 |
//! | `ncat -U` | 2.9 MB | 12 |
//!
//! # Rules
//!
//! Three properties are necessary. If you weaken one, the design fails:
//!
//! * This program does not read the messages. Thus it cannot damage a message, change the sequence
//!   of the messages, or discard one. The socket that accepts the connection selects which tools the
//!   connection can use. Each door of a backend is a different socket with a different name, and
//!   `mcpcat liebefechten-caption` is the full mechanism.
//! * If the daemon stops during a call, this program does not conceal it. The socket closes, the
//!   process exits, the output closes, and the calls of the client fail. The calls do not stop and
//!   wait. A more agreeable result would be incorrect data.
//! * The output carries the bytes of the daemon and no other bytes. One incorrect `println!` makes
//!   the protocol data unusable. Send diagnostic messages to the error output, which the client
//!   captures or ignores.
//!
//! The exit codes are the same as the `ncat` exit codes: 0 for no error, 1 for a connection error,
//! and 2 for an incorrect command line.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::{env, process, thread};

const USAGE: &str = "\
usage: mcpcat <backend-door|socket-path>
       mcpcat -U <socket-path>

Connects an MCP client's stdio to a daemon that listens on a Unix socket.
Equivalent to `ncat -U <socket>`, but smaller.

An argument that has '/' in it is a socket path; any other argument names a
backend door, whose socket is $XDG_RUNTIME_DIR/mcp-<backend-door>.sock.
The -U option is accepted, so that a command written for ncat also operates
here.

Exit codes are the ncat exit codes: 0 no error, 1 connection error, 2 command
line error.

  mcpcat botparty
  mcpcat liebefechten-readonly
  mcpcat -U /run/user/1000/mcp-botparty.sock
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

/// Reads the command line. `-U` is accepted because `ncat` uses it, so that a command written for
/// `ncat` also operates here. Any other option, or a second target, is an error: the caller is
/// confused, and this program must not select one of the possible meanings for them.
fn parse(args: impl Iterator<Item = String>) -> Args {
    let mut target = None;
    let mut after_u = false;
    for arg in args {
        if after_u {
            after_u = false;
            target = Some(arg);
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return Args::Help,
            "-U" | "--unixsock" if target.is_none() => after_u = true,
            _ if target.is_some() || arg.starts_with('-') => return Args::Usage,
            _ => target = Some(arg),
        }
    }
    match target {
        // `-U` with no path after it is as incomplete as no argument at all.
        Some(target) if !after_u => Args::Run { target },
        _ => Args::Usage,
    }
}

fn splice(sock: &Path) -> Result<i32, String> {
    let daemon = UnixStream::connect(sock).map_err(|e| unreachable(sock, &e))?;

    // One socket, two descriptors: `try_clone` points both threads at the same open connection, and
    // that shared state is exactly what lets the half-close below reach the daemon's read side.
    let upstream = daemon
        .try_clone()
        .map_err(|e| format!("cannot split the socket: {e}"))?;

    thread::spawn(move || {
        // Deliberately not `.lock()`: a `StdinLock` holds a `MutexGuard`, which is not `Send`, so it
        // could not move into this thread. Taking the per-call lock via `io::stdin()` is free at this
        // traffic level.
        match pump(io::stdin(), &upstream) {
            Ok(()) => {}
            Err((Half::Read, e)) => {
                if !ended(&e) {
                    eprintln!("mcpcat: reading stdin: {e}");
                }
            }
            Err((Half::Write, e)) => {
                if !ended(&e) {
                    eprintln!("mcpcat: writing to the daemon: {e}");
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
    // The exit codes are the `ncat` exit codes, so that this program is a replacement for `ncat -U`.
    // 0 shows a correct end of the session, and 1 shows a connection error. The daemon that closes
    // the socket correctly is a correct end, even if the client is still there: the client sends the
    // end of its input, or the daemon exits when it has no work. Only a connection that the far end
    // stops is an error, and the kernel identifies that as `ConnectionReset`.
    match pump(&daemon, io::stdout()) {
        Ok(()) => Ok(0),
        // The output stopped, thus the client is gone. That is a correct end of the session.
        Err((Half::Write, _)) => Ok(0),
        Err((Half::Read, e)) if e.kind() == io::ErrorKind::ConnectionReset => Ok(1),
        Err((Half::Read, e)) if ended(&e) => Ok(0),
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
    eprintln!("mcpcat: {msg}");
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
                 mcpcat /run/user/<uid>/mcp-{target}.sock"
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
             (`systemctl --user enable --now mcp-<backend>-<door>.socket`), or run the daemon by hand."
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

    /// `mcpcat -U <path>` must give the same result as `mcpcat <path>`, or the statement that this
    /// program is a replacement for `ncat -U` is not true.
    #[test]
    fn the_ncat_option_gives_the_same_result_as_a_bare_path() {
        let bare = match args(&["/run/user/1000/mcp-botparty.sock"]) {
            Args::Run { target } => target,
            _ => panic!("a bare path must parse"),
        };
        for spelling in [
            vec!["-U", "/run/user/1000/mcp-botparty.sock"],
            vec!["--unixsock", "/run/user/1000/mcp-botparty.sock"],
        ] {
            match args(&spelling) {
                Args::Run { target } => assert_eq!(target, bare, "{spelling:?}"),
                _ => panic!("{spelling:?} must parse"),
            }
        }
    }

    #[test]
    fn a_missing_name_a_flag_or_a_second_name_is_a_usage_error() {
        for list in [
            vec![],
            vec!["--admin", "botparty"],
            vec!["a", "b"],
            vec!["-U"],
            vec!["-U", "a", "b"],
            vec!["botparty", "-U", "a"],
        ] {
            assert!(
                matches!(args(&list), Args::Usage),
                "should have refused {list:?}"
            );
        }
    }
}
