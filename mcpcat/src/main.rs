//! Relay between a client's stdio and a daemon's Unix socket.
//!
//! An MCP client can start a program and talk to it over stdio. It cannot open a Unix socket. The
//! daemons in this project listen on a Unix socket. This program connects the two: it reads stdin
//! and writes it to the socket, and it reads the socket and writes it to stdout.
//!
//! # Why this program is necessary
//!
//! MCP has two standard transports: stdio and Streamable HTTP. The specification also says the
//! stdio wire format works without change over a Unix socket. A Unix socket is therefore a
//! permitted transport, but a custom one. A client can support it, and no client this project uses
//! does. This program supplies the missing part. When a client can open a Unix socket, you can
//! delete this program.
//!
//! # Why not ncat or socat
//!
//! `ncat -U <socket>` does the same work, and `socat -t60 STDIO UNIX-CONNECT:<socket>` does too.
//! This program is smaller. One connection costs 0.5 MB PSS, against 1.3 MB for socat and 2.9 MB
//! for ncat. That difference in size is why we keep our own program instead of ncat.
//!
//! Both need an option to behave, which is the other reason to prefer our own. Give `socat` the
//! `-t60`: without it, socat closes the connection half a second after the input ends, and a tool
//! that takes longer than that loses its result. Never give `ncat` the `--no-shutdown`: the daemon
//! then never sees the end of the input, and the client waits for a reply that cannot come.
//!
//! # Rules
//!
//! Three properties must hold. The design fails if you weaken one.
//!
//! - This program does not read the messages. It cannot damage a message, change the order, or
//!   drop one. The socket that accepts the connection decides which tools the connection sees.
//! - If the daemon stops during a call, this program does not hide it. The socket closes, the
//!   process exits, stdout closes, and the client fails its pending calls. If this program invented
//!   a nicer answer instead, the client would act on false data.
//! - Only the daemon's bytes reach stdout. One wrong `println!` corrupts the stream. Diagnostic
//!   messages go to stderr, which the client captures or ignores.
//!
//! The exit codes are the ncat exit codes: 0 for no error, 1 for a connection error, 2 for a
//! command line error.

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

/// The buffer size for one read.
///
/// Two of these exist per connection, one per direction. `vec![0u8; CHUNK]` writes every page, so this
/// size is resident from the start, and it is most of what a connection costs. 8 KiB holds a whole
/// message in one read for the traffic these daemons carry. A larger message costs one more read and
/// write per extra chunk, about two microseconds against a 46 microsecond round trip.
const CHUNK: usize = 8 * 1024;

fn main() {
    let target = match parse(env::args().skip(1)) {
        Args::Run { target } => target,
        Args::Help => return print!("{USAGE}"),
        Args::Usage => {
            eprint!("{USAGE}");
            process::exit(2)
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

/// Reads the command line. `-U` is accepted because ncat uses it, so a command written for ncat
/// also works here. Any other option, or a second target, is a usage error.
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
        // `-U` with no path after it is incomplete, the same as no argument at all.
        Some(target) if !after_u => Args::Run { target },
        _ => Args::Usage,
    }
}

/// Connects to the socket, then copies bytes both ways until one side ends.
fn splice(sock: &Path) -> Result<i32, String> {
    let daemon = UnixStream::connect(sock).map_err(|e| unreachable(sock, &e))?;

    // Two handles onto the same connection, one per thread. The shared connection is what lets the
    // write half close below reach the daemon's read side.
    let upstream = daemon
        .try_clone()
        .map_err(|e| format!("cannot split the socket: {e}"))?;

    thread::spawn(move || {
        // Not io::stdin().lock(): a StdinLock is not Send and cannot move into this thread. The
        // per-call lock inside io::stdin() costs nothing at this traffic level.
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
        // Close only the write half. A reply already on its way must still arrive. To the daemon,
        // the end of our input means "finish the owed replies, then close", not "stop now".
        let _ = upstream.shutdown(Shutdown::Write);
    });

    // This thread owns the daemon-to-stdout copy. The daemon closing ends the connection, so the
    // process ends with it. Exit 0 is a correct end, even while the client is still connected. Exit
    // 1 is only a connection the far end reset: a Unix socket has no RST, so the kernel reports
    // ConnectionReset when the daemon closes with unread data still in the queue.
    match pump(&daemon, io::stdout()) {
        Ok(()) => Ok(0),
        Err((Half::Write, _)) => Ok(0),
        Err((Half::Read, e)) if e.kind() == io::ErrorKind::ConnectionReset => Ok(1),
        Err((Half::Read, e)) if ended(&e) => Ok(0),
        Err((Half::Read, e)) => Err(format!("reading from the daemon: {e}")),
    }
}

/// Which half of a `pump` failed: the read side or the write side. The two need different error
/// text and different exit codes, so `pump` reports which one.
enum Half {
    Read,
    Write,
}

/// Copies bytes from `from` to `to` in chunks, until `from` reaches its end.
///
/// The flush after every chunk sets the latency. `stdout` is a `LineWriter` that holds data until a
/// newline, so an implicit flush would tie forwarding latency to where a newline falls in a chunk.
/// The buffer is on the heap, so its size does not depend on the thread's stack.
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

/// True when an error is the normal end of a connection, not a fault worth reporting.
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

/// Turns the target into a socket path. A target with a `/` is a path. Any other target names a
/// backend door, whose socket is `$XDG_RUNTIME_DIR/mcp-<target>.sock`. The runtime directory is a
/// parameter, so this function is pure and the tests need no environment.
fn resolve(target: &str, runtime_dir: Option<OsString>) -> Result<PathBuf, String> {
    if target.contains('/') {
        return Ok(PathBuf::from(target));
    }
    // Do not guess /run/user/<uid>. A wrong guess fails as "No such file" and hides the real cause,
    // which is usually that we are not in a login session. Refuse and explain instead.
    runtime_dir
        .map(|dir| PathBuf::from(dir).join(format!("mcp-{target}.sock")))
        .ok_or_else(|| {
            format!(
                "XDG_RUNTIME_DIR is not set, so there is no per-user runtime directory to look in - \
                 usually this means we are not inside a login session. Pass the socket path instead: \
                 mcpcat /run/user/<uid>/mcp-{target}.sock"
            )
        })
}

/// Turns a failed `connect` into a message you can act on, with the fix for the two errors you will
/// meet most.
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

    /// `mcpcat -U <path>` must give the same result as `mcpcat <path>`, or the claim that this
    /// program replaces `ncat -U` is false.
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
