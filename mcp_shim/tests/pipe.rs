//! Drives the real shim binary with a fake daemon, so what is tested is the thing agents run.
//!
//! The "daemon" is a `UnixListener` in the test process: the shim's whole job is to move bytes between
//! a pipe and a socket, so anything on the other end of the socket will do.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::{env, fs};

const SHIM: &str = env!("CARGO_BIN_EXE_mcp_shim");

struct Fixture {
    dir: PathBuf,
    listener: UnixListener,
    sock: PathBuf,
}

fn fixture() -> Fixture {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = env::temp_dir().join(format!(
        "shim-test-{}-{}",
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
    /// Start the shim pointed at our socket and accept its connection.
    fn start(&self, args: &[&str]) -> (Child, ChildStdin, BufReader<ChildStdout>, UnixStream) {
        let mut child = Command::new(SHIM)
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

    // Exactly what the client wrote, byte for byte: the shim parses nothing, so it can change nothing.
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

    // The client's first message must be the daemon's first message. The shim has no handshake of its
    // own — which door it connected to is what says whether admin tools exist.
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize"}}"#).unwrap();
    assert!(read_line(&mut from_daemon).contains("initialize"));

    let _ = child.kill();
}

#[test]
fn a_daemon_that_vanishes_mid_session_ends_the_shim_and_says_so_in_its_exit_code() {
    let f = fixture();
    let (mut child, _stdin, mut stdout, daemon) = f.start(&[]);

    drop(daemon); // the daemon dies while the agent is still attached

    // stdout closing is what the client reads as "the server is gone", so it must actually close
    // rather than the shim sitting there holding it open.
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    assert!(rest.is_empty(), "unexpected output: {rest:?}");

    let status = child.wait().unwrap();
    assert_eq!(
        status.code(),
        Some(1),
        "a daemon vanishing under a live session is not a clean exit"
    );
}

#[test]
fn the_agent_letting_go_is_a_clean_exit() {
    let f = fixture();
    let (mut child, stdin, _stdout, daemon) = f.start(&[]);
    let mut from_daemon = BufReader::new(daemon.try_clone().unwrap());

    drop(stdin); // the agent closed us

    // The daemon must see EOF — that is the shim's half-close, and it is what tells a real daemon the
    // session is over while leaving it free to finish what it owes.
    let mut left = String::new();
    from_daemon.read_to_string(&mut left).unwrap();
    assert!(left.is_empty());

    // Both handles must go: while any clone is open the socket is open, and the shim would sit here
    // waiting for a reply that is never coming.
    drop(from_daemon);
    drop(daemon);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn a_missing_socket_explains_itself_and_exits_1() {
    let out = Command::new(SHIM)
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
        let out = Command::new(SHIM).args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "for {args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("usage:"));
    }
}
