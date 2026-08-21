//! End-to-end tests for the `mcpcat` binary.
//!
//! Each test spawns the compiled binary, not a re-implementation, and points it at a fake daemon: a
//! `UnixListener` in the test process. `mcpcat` moves bytes between a pipe and a socket, so whatever
//! sits on the far end of the socket will do.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::{env, fs};

const MCPCAT: &str = env!("CARGO_BIN_EXE_mcpcat");

struct Fixture {
    dir: PathBuf,
    listener: UnixListener,
    sock: PathBuf,
}

fn fixture() -> Fixture {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = env::temp_dir().join(format!(
        "mcpcat-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("mcp-fake.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    Fixture {
        dir,
        listener,
        sock,
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Fixture {
    /// Start `mcpcat` against the fixture socket and accept the connection it dials, handing back the
    /// child's stdio and our end of the socket.
    fn start(&self, args: &[&str]) -> (Child, ChildStdin, BufReader<ChildStdout>, UnixStream) {
        let mut child = Command::new(MCPCAT)
            .args(args)
            .arg(&self.sock)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (daemon, _) = self.listener.accept().unwrap();
        (child, stdin, stdout, daemon)
    }
}

fn read_line(from: &mut impl BufRead) -> String {
    let mut line = String::new();
    from.read_line(&mut line).unwrap();
    line.trim_end().to_owned()
}

#[test]
fn bytes_go_both_ways_unchanged() {
    let f = fixture();
    let (mut child, mut stdin, mut stdout, daemon) = f.start(&[]);
    let mut from_daemon = BufReader::new(daemon.try_clone().unwrap());

    // With no parser in the path, the daemon gets exactly the bytes the client sent, and the client
    // gets exactly the daemon's reply.
    let request = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;
    writeln!(stdin, "{request}").unwrap();
    assert_eq!(read_line(&mut from_daemon), request);

    let reply = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#;
    writeln!(&daemon, "{reply}").unwrap();
    assert_eq!(read_line(&mut stdout), reply);

    let _ = child.kill();
}

#[test]
fn nothing_of_ours_is_ever_added_to_the_stream() {
    let f = fixture();
    let (mut child, mut stdin, _stdout, daemon) = f.start(&[]);
    let mut from_daemon = BufReader::new(daemon.try_clone().unwrap());

    // The first thing the daemon sees is the client's own initialize; mcpcat adds no greeting. Whether
    // admin tools are offered is decided by which socket mcpcat dialed, not by mcpcat.
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize"}}"#).unwrap();
    assert!(read_line(&mut from_daemon).contains("initialize"));

    let _ = child.kill();
}

/// A daemon that closes the socket cleanly ends the session cleanly, with exit 0. This is the ncat rule,
/// which mcpcat follows so it can replace `ncat -U`. The client learns the daemon is gone from the
/// closed output, not from the exit code, so the output must actually reach its end.
#[test]
fn a_daemon_that_closes_correctly_is_a_clean_exit() {
    let f = fixture();
    let (mut child, _stdin, mut stdout, daemon) = f.start(&[]);

    drop(daemon); // the daemon closes while the client is still connected

    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    assert!(rest.is_empty(), "unexpected output: {rest:?}");

    assert_eq!(child.wait().unwrap().code(), Some(0));
}

/// A connection the far end stops mid-request is a connection error, with exit 1. A Unix socket has no
/// RST; the kernel reports ECONNRESET when a socket closes with data still unread in its queue. So the
/// test sends a request and closes the daemon without reading it.
#[test]
fn a_daemon_that_stops_with_a_request_unread_exits_1() {
    let f = fixture();
    let (mut child, mut stdin, _stdout, daemon) = f.start(&[]);

    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
        .unwrap();
    stdin.flush().unwrap();
    // Give the request time to reach the daemon's receive queue, where it stays unread.
    std::thread::sleep(std::time::Duration::from_millis(200));
    drop(daemon);

    assert_eq!(child.wait().unwrap().code(), Some(1));
}

#[test]
fn the_agent_letting_go_is_a_clean_exit() {
    let f = fixture();
    let (mut child, stdin, _stdout, daemon) = f.start(&[]);
    let mut from_daemon = BufReader::new(daemon.try_clone().unwrap());

    drop(stdin); // the agent hangs up

    // The half-close reaches the daemon as EOF, which is how a real daemon learns the session ended
    // while it still owes a reply.
    let mut left = String::new();
    from_daemon.read_to_string(&mut left).unwrap();
    assert!(left.is_empty());

    // Every descriptor must drop. One surviving clone keeps the socket open, and mcpcat would block here
    // waiting for a reply that never comes.
    drop(from_daemon);
    drop(daemon);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn a_missing_socket_explains_itself_and_exits_1() {
    let out = Command::new(MCPCAT)
        .arg("/nonexistent/dir/mcp-nope.sock")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("Nothing is listening there"), "{said}");
    assert!(said.contains("socket unit"), "{said}");
}

#[test]
fn a_usage_error_exits_2_so_a_unit_can_tell_it_from_a_crash() {
    for args in [vec![], vec!["--admin"], vec!["a", "b"]] {
        let out = Command::new(MCPCAT).args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "for {args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("usage:"));
    }
}
