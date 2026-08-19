//! Test scaffolding that talks to a real daemon over a real socket.
//!
//! It belongs in the spine, not in each backend's tests, because "start the binary and speak to it" is
//! the same chore for everyone — a spine built to make backends cheap should make their tests cheap too.
//! Crucially these tests walk the genuine production path: a spawned binary, a real socket,
//! newline-delimited JSON-RPC. A lie in that path cannot hide behind a faked layer, so a green test
//! here means the real thing works.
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

/// A spawned backend with its own sockets and its own runtime dir; killing and cleanup happen on drop.
pub struct Daemon {
    child: Child,
    dir: PathBuf,
    pub sock: PathBuf,
    pub admin_sock: PathBuf,
}

impl Daemon {
    /// Launch `bin` inside its own `XDG_RUNTIME_DIR` and block until it is accepting connections.
    ///
    /// The runtime dir is private on purpose: a test must never connect to, or obstruct, the daemon
    /// the developer truly has running.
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
            // Strip every listener systemd might have passed: the daemon must bind its own sockets.
            // Both construction paths have to work — the units use the handed-over one, these tests
            // exercise the by-hand one — or `mcp_shim`'s error hints start lying.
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

    /// Open a session on the everyday socket.
    pub fn connect(&self) -> Conn {
        Conn::to(&self.sock)
    }

    /// Open a session on the `-admin` socket, where the admin tools are visible too.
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

/// A single session against a daemon: the same object an agent's `mcp_shim` or a page holds.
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

    /// Write one request, then block until the reply bearing its id arrives. Any notifications seen in
    /// between are parked for [`Conn::notifications`], never confused with the answer.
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

    /// Convenience for `tools/call`, the request tests use the most.
    pub fn tool(&mut self, name: &str, args: Value) -> Value {
        self.call("tools/call", json!({ "name": name, "arguments": args }))
    }

    /// The tool reply's text payload, success or `isError` alike.
    pub fn text(&mut self, name: &str, args: Value) -> String {
        let reply = self.tool(name, args);
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text in {reply}"))
            .to_owned()
    }

    /// Fetch a resource and return it parsed as JSON — the form a page consumes.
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

    /// Block for whatever message arrives next. If the daemon is dead this panics instead of hanging.
    pub fn recv(&mut self) -> Value {
        let mut line = String::new();
        let read = self.reader.read_line(&mut line).expect("read");
        assert!(read > 0, "the daemon closed the connection");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON: {line:?}: {e}"))
    }

    /// Every notification collected on this connection, including any not yet read off the socket.
    pub fn notifications(&mut self) -> &[Value] {
        &self.pub_notifications
    }

    /// Block — or after a bounded wait, panic — until a `notifications/resources/updated` for `uri`
    /// turns up, already-seen ones included. This asserts a push existed; it does not assume one.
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
