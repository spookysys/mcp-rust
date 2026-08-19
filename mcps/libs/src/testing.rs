//! Scaffolding for driving a real daemon over a real socket.
//!
//! It lives in the spine rather than in each backend's tests because it is the same work every time,
//! and because a spine whose job is to make backends cheap should make their *tests* cheap too. A test
//! using this drives exactly the path production takes — a spawned binary, a socket, newline-delimited
//! JSON-RPC — so it cannot pass while the real thing is broken.
//!
//! ```ignore
//! let daemon = Daemon::start(env!("CARGO_BIN_EXE_botparty"), "botparty");
//! let mut conn = daemon.connect();          // or connect_admin() for the admin door
//! conn.initialize();
//! assert_eq!(conn.call("tools/call", json!({ "name": "guests" }))["result"]["isError"], false);
//! ```

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use serde_json::{Value, json};

/// A backend running on a socket of its own, in a runtime directory of its own, killed on drop.
pub struct Daemon {
    child: Child,
    dir: PathBuf,
    pub sock: PathBuf,
    pub admin_sock: PathBuf,
}

impl Daemon {
    /// Start `bin` with a private `XDG_RUNTIME_DIR` and wait until it accepts.
    ///
    /// A private directory rather than the real one, so a test can never talk to — or stand in the way
    /// of — the daemon the developer is actually running.
    pub fn start(bin: &str, name: &str) -> Daemon {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "mcp-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("a temp runtime dir");
        let sock = dir.join(format!("mcp-{name}.sock"));
        let admin_sock = dir.join(format!("mcp-{name}-admin.sock"));

        let child = Command::new(bin)
            .env("XDG_RUNTIME_DIR", &dir)
            // Nothing systemd passed us: the daemon must bind the path itself. Both paths have to work
            // or the shim's error hints lie, so tests exercise this one and the units exercise the other.
            .env_remove("LISTEN_FDS")
            .env_remove("LISTEN_PID")
            .stdin(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("cannot start {bin}: {e}"));

        let deadline = Instant::now() + Duration::from_secs(5);
        while UnixStream::connect(&sock).is_err() {
            assert!(
                Instant::now() < deadline,
                "{name} never accepted on {}",
                sock.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
        Daemon {
            child,
            dir,
            sock,
            admin_sock,
        }
    }

    /// The everyday door.
    pub fn connect(&self) -> Conn {
        Conn::to(&self.sock)
    }

    /// The admin door: the same tools plus the admin ones.
    pub fn connect_admin(&self) -> Conn {
        Conn::to(&self.admin_sock)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// One session on a daemon: the same thing an agent's shim or a page holds.
pub struct Conn {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: i64,
    pub_notifications: Vec<Value>,
}

impl Conn {
    fn to(sock: &std::path::Path) -> Conn {
        let stream =
            UnixStream::connect(sock).unwrap_or_else(|e| panic!("connect {}: {e}", sock.display()));
        let reader = BufReader::new(stream.try_clone().expect("clone"));
        Conn {
            stream,
            reader,
            next_id: 0,
            pub_notifications: Vec::new(),
        }
    }

    pub fn initialize(&mut self) -> Value {
        let reply = self.call(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "mcp::testing", "version": "0" }
            }),
        );
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        reply
    }

    /// One request, and the reply that carries its id. Notifications arriving meanwhile are kept for
    /// [`Conn::notifications`] rather than being mistaken for the answer.
    pub fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let msg = self.recv();
            if msg.get("id").and_then(Value::as_i64) == Some(id) {
                return msg;
            }
            self.pub_notifications.push(msg);
        }
    }

    /// Shorthand for the call every test makes most.
    pub fn tool(&mut self, name: &str, args: Value) -> Value {
        self.call("tools/call", json!({ "name": name, "arguments": args }))
    }

    /// The text a tool answered with, whether it succeeded or not.
    pub fn text(&mut self, name: &str, args: Value) -> String {
        let reply = self.tool(name, args);
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text in {reply}"))
            .to_owned()
    }

    /// Read a resource and parse it. The shape a page works in.
    pub fn resource(&mut self, uri: &str) -> Value {
        let reply = self.call("resources/read", json!({ "uri": uri }));
        let text = reply["result"]["contents"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text in {reply}"));
        serde_json::from_str(text).unwrap_or_else(|e| panic!("not JSON: {text:?}: {e}"))
    }

    pub fn send(&mut self, msg: &Value) {
        let mut line = msg.to_string().into_bytes();
        line.push(b'\n');
        self.stream.write_all(&line).expect("write");
    }

    /// The next message, whatever it is. Panics rather than hanging if the daemon has gone.
    pub fn recv(&mut self) -> Value {
        let mut line = String::new();
        let read = self.reader.read_line(&mut line).expect("read");
        assert!(read > 0, "the daemon closed the connection");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON: {line:?}: {e}"))
    }

    /// Notifications seen so far, plus any waiting to be read.
    pub fn notifications(&mut self) -> &[Value] {
        &self.pub_notifications
    }

    /// Wait for a `notifications/resources/updated` naming `uri`, or panic. Proves a push arrived
    /// rather than assuming it did.
    pub fn expect_update(&mut self, uri: &str) {
        let names = |v: &Value| {
            v["method"] == "notifications/resources/updated" && v["params"]["uri"] == uri
        };
        if self.pub_notifications.iter().any(names) {
            return;
        }
        for _ in 0..50 {
            let msg = self.recv();
            if names(&msg) {
                return;
            }
            self.pub_notifications.push(msg);
        }
        panic!("no update for {uri}");
    }
}
