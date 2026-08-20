//! Test scaffolding that talks to a real daemon over a real socket.
//!
//! It belongs in the spine, not in each backend's tests, because "start the binary and speak to it" is
//! the same chore for everyone - a spine built to make backends cheap should make their tests cheap too.
//! Crucially these tests walk the genuine production path: a spawned binary, a real socket,
//! newline-delimited JSON-RPC. A lie in that path cannot hide behind a faked layer, so a green test
//! here means the real thing works.
//!
//! ```ignore
//! let daemon = Daemon::start(env!("CARGO_BIN_EXE_botpartyd"), "botparty");
//! let mut conn = daemon.connect();          // or door("admin") for a named one
//! conn.open();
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
    name: String,
    /// The private `XDG_RUNTIME_DIR` this daemon was given, for a test that needs to hand a child
    /// process the same one.
    pub dir: PathBuf,
}

impl Daemon {
    /// Launch `bin` inside its own `XDG_RUNTIME_DIR`.
    ///
    /// The runtime dir is private on purpose: a test must never connect to, or obstruct, the daemon
    /// the developer truly has running.
    ///
    /// Waiting for the daemon to come up belongs to [`Daemon::door`], not here: a backend need not
    /// have a bare door, so there is no one socket this function could sensibly block on.
    pub fn start(bin: &str, name: &str) -> Daemon {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "mcp-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("a temp runtime dir");

        let child = Command::new(bin)
            .env("XDG_RUNTIME_DIR", &dir)
            // Strip every listener systemd might have passed: the daemon must bind its own sockets.
            // Both construction paths have to work - the units use the handed-over one, these tests
            // exercise the by-hand one - or `mcpcat`'s error hints start lying.
            .env_remove("LISTEN_FDS")
            .env_remove("LISTEN_PID")
            .stdin(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("cannot start {bin}: {e}"));

        Daemon {
            child,
            name: name.to_owned(),
            dir,
        }
    }

    /// Open a session on a named door, blocking until the daemon is accepting there.
    pub fn door(&self, suffix: &str) -> Conn {
        self.dial(&self.dir.join(format!("mcp-{}-{suffix}.sock", self.name)))
    }

    /// Open a session on the bare door, for a backend that declares one.
    pub fn connect(&self) -> Conn {
        self.dial(&self.dir.join(format!("mcp-{}.sock", self.name)))
    }

    fn dial(&self, sock: &std::path::Path) -> Conn {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match UnixStream::connect(sock) {
                Ok(stream) => return Conn::on(stream),
                Err(e) => assert!(
                    Instant::now() < deadline,
                    "{} never accepted on {}: {e}",
                    self.name,
                    sock.display()
                ),
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A single session against a daemon: the same object an agent's `mcpcat` or a page holds.
pub struct Conn {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: i64,
    pub_notifications: Vec<Value>,
    /// The subscriptions opened on this connection, so a notification can be matched to one.
    subscriptions: Vec<Value>,
    /// Whether each request should ask to be told how far along the work is.
    progress: bool,
    /// The lowest level of log record each request should ask for. Only the newer protocol puts it on
    /// a request; the older one has already sent `logging/setLevel` by the time this is read.
    #[cfg_attr(not(feature = "modern"), allow(dead_code))]
    logging: Option<&'static str>,
}

impl Conn {
    fn on(stream: UnixStream) -> Conn {
        let reader = BufReader::new(stream.try_clone().expect("clone"));
        Conn {
            stream,
            reader,
            next_id: 0,
            pub_notifications: Vec::new(),
            subscriptions: Vec::new(),
            progress: false,
            logging: None,
        }
    }

    /// Ask to be told how far along each later call is.
    ///
    /// Both protocols opt in the same way, on the request, so this needs no branch.
    pub fn wants_progress(&mut self) {
        self.progress = true;
    }

    /// Ask to hear log records at this level or above.
    ///
    /// The two protocols ask differently: the newer one says so on each request, the older one says it
    /// once for the connection. A test says `wants_logs` and never learns which.
    #[cfg(feature = "modern")]
    pub fn wants_logs(&mut self, level: &'static str) {
        self.logging = Some(level);
    }

    /// The same, for the build that serves the `initialize` era.
    #[cfg(not(feature = "modern"))]
    pub fn wants_logs(&mut self, level: &'static str) {
        self.call("logging/setLevel", json!({ "level": level }));
    }

    /// Open the connection the way this build's protocol requires, and return how the daemon named
    /// itself as `{ name, version }`.
    ///
    /// The two builds open differently, so a test says `open()` and stays free of the protocol era.
    /// The checks that *are* era-specific live here, which gives every test that opens a connection a
    /// real assertion about the version on the wire.
    #[cfg(feature = "modern")]
    pub fn open(&mut self) -> Value {
        let reply = self.call("server/discover", json!({}));
        let versions = &reply["result"]["supportedVersions"];
        assert!(
            versions
                .as_array()
                .is_some_and(|v| v.iter().any(|v| v == crate::rpc::PROTOCOL)),
            "the daemon must serve {}: {reply}",
            crate::rpc::PROTOCOL
        );
        reply["result"]["_meta"]["io.modelcontextprotocol/serverInfo"].clone()
    }

    /// The same, for the build that serves the `initialize` era.
    #[cfg(not(feature = "modern"))]
    pub fn open(&mut self) -> Value {
        let reply = self.call(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "mcp::testing", "version": "0" }
            }),
        );
        assert_eq!(
            reply["result"]["protocolVersion"], "2025-11-25",
            "the daemon must echo the version it was asked for: {reply}"
        );
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        reply["result"]["serverInfo"].clone()
    }

    /// Write one request, then block until the reply bearing its id arrives. Any notifications seen in
    /// between are parked for [`Conn::notifications`], never confused with the answer.
    pub fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.request(id, method, params);
        loop {
            let msg = self.recv();
            if msg.get("id").and_then(Value::as_i64) == Some(id) {
                cacheable(method, &msg);
                return msg;
            }
            self.pub_notifications.push(msg);
        }
    }

    /// Send a request without waiting for the reply, under an id of the caller's choosing.
    ///
    /// Every request carries what its protocol requires, so a test never writes the metadata itself
    /// and cannot forget it. Use this when the test is about ids or about two requests being live at
    /// once; use [`Conn::call`] otherwise.
    pub fn request(&mut self, id: i64, method: &str, params: Value) {
        let mut params = params;
        #[cfg(feature = "modern")]
        {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": crate::rpc::PROTOCOL,
                "io.modelcontextprotocol/clientInfo": { "name": "mcp::testing", "version": "0" },
                "io.modelcontextprotocol/clientCapabilities": {},
            });
            if let Some(level) = self.logging {
                params["_meta"]["io.modelcontextprotocol/logLevel"] = json!(level);
            }
        }
        if self.progress {
            params["_meta"]["progressToken"] = json!(id);
        }
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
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

    /// Follow the cursor to the end, the way a client does, and return every item.
    ///
    /// `field` is what the list is called in the result: `tools`, `resources`, `prompts`,
    /// `resourceTemplates`.
    pub fn list_all(&mut self, method: &str, field: &str) -> Vec<Value> {
        let mut items = Vec::new();
        let mut params = json!({});
        loop {
            let reply = self.call(method, params);
            let page = reply["result"][field]
                .as_array()
                .unwrap_or_else(|| panic!("no `{field}` in {reply}"));
            items.extend(page.iter().cloned());
            match reply["result"]["nextCursor"].as_str() {
                Some(cursor) => params = json!({ "cursor": cursor }),
                None => return items,
            }
        }
    }

    /// Build a prompt, and return its messages.
    pub fn prompt(&mut self, name: &str, args: Value) -> Value {
        self.call("prompts/get", json!({ "name": name, "arguments": args }))
    }

    /// Ask what could fill in an argument that is part way typed.
    ///
    /// `reference` is either `{"type":"ref/prompt","name":...}` or `{"type":"ref/resource","uri":...}`.
    pub fn suggestions(&mut self, reference: Value, argument: &str, typed: &str) -> Vec<String> {
        let reply = self.call(
            "completion/complete",
            json!({ "ref": reference, "argument": { "name": argument, "value": typed } }),
        );
        reply["result"]["completion"]["values"]
            .as_array()
            .unwrap_or_else(|| panic!("no completion in {reply}"))
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    }

    /// Every notification of one method seen on this connection so far.
    pub fn seen(&self, method: &str) -> Vec<&Value> {
        self.pub_notifications
            .iter()
            .filter(|v| v["method"] == method)
            .collect()
    }

    /// Fetch a resource and return it parsed as JSON - the form a page consumes.
    pub fn resource(&mut self, uri: &str) -> Value {
        let reply = self.call("resources/read", json!({ "uri": uri }));
        let text = reply["result"]["contents"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text in {reply}"));
        serde_json::from_str(text).unwrap_or_else(|e| panic!("not JSON: {text:?}: {e}"))
    }

    /// Subscribe to every uri given, and return the subscription's id.
    ///
    /// The newer protocol opens a subscription as a request that stays open, so this blocks for the
    /// acknowledgment rather than for a response: the response never comes while the subscription
    /// lives. The older one has no id and no acknowledgment, so it answers `null`.
    #[cfg(feature = "modern")]
    pub fn watch(&mut self, uris: &[&str]) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.request(
            id,
            "subscriptions/listen",
            json!({ "notifications": { "resourceSubscriptions": uris } }),
        );

        let id = json!(id);
        for _ in 0..50 {
            let msg = self.recv();
            let acknowledged = msg["method"] == "notifications/subscriptions/acknowledged"
                && msg["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"] == id;
            self.pub_notifications.push(msg);
            if acknowledged {
                self.subscriptions.push(id.clone());
                return id;
            }
        }
        panic!("the daemon never acknowledged the subscription");
    }

    /// The same, for the build that serves the `initialize` era.
    #[cfg(not(feature = "modern"))]
    pub fn watch(&mut self, uris: &[&str]) -> Value {
        for uri in uris {
            self.call("resources/subscribe", json!({ "uri": uri }));
        }
        Value::Null
    }

    /// End a subscription, the way this build's protocol ends one.
    ///
    /// The newer protocol cancels the request that opened it, and the older one drops the uris one at
    /// a time. Both mean the same thing: nobody is watching any more.
    #[cfg(feature = "modern")]
    pub fn unwatch(&mut self, subscription: &Value, _uris: &[&str]) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": subscription },
        }));
        self.subscriptions.retain(|s| s != subscription);

        // A notification gets no reply, so nothing here would say when the daemon had acted on it.
        // The daemon handles a notification on the thread that reads the connection, before it reads
        // the next line, so an answer to any later request proves the cancellation already happened.
        self.call("ping", json!({}));
    }

    /// The same, for the build that serves the `initialize` era.
    #[cfg(not(feature = "modern"))]
    pub fn unwatch(&mut self, _subscription: &Value, uris: &[&str]) {
        for uri in uris {
            self.call("resources/unsubscribe", json!({ "uri": uri }));
        }
    }

    /// Drop the notifications seen so far, so a later assertion is about what happens next.
    pub fn forget_notifications(&mut self) {
        self.pub_notifications.clear();
    }

    /// Force a round trip, then assert that no update for `uri` arrived.
    ///
    /// The daemon writes every message for a connection through one writer, in order, so a
    /// notification the daemon had already decided to send is on the socket before the reply to this
    /// request. Seeing the reply and no update is therefore evidence, not a guess.
    pub fn expect_no_update(&mut self, uri: &str) {
        self.call("tools/list", json!({}));
        let seen: Vec<&Value> = self
            .pub_notifications
            .iter()
            .filter(|v| {
                v["method"] == "notifications/resources/updated" && v["params"]["uri"] == uri
            })
            .collect();
        assert!(
            seen.is_empty(),
            "an update for {uri} still arrived: {seen:?}"
        );
    }

    /// Close the write half, the way a one-shot pipe does when its input ends.
    ///
    /// The daemon still owes an answer to anything already sent, so the connection stays readable.
    pub fn done_sending(&mut self) {
        self.stream
            .shutdown(std::net::Shutdown::Write)
            .expect("shutdown the write half");
    }

    pub fn send(&mut self, msg: &Value) {
        let mut line = msg.to_string().into_bytes();
        line.push(b'\n');
        self.stream.write_all(&line).expect("write");
    }

    /// Block for whatever message arrives next. If the daemon is dead this panics instead of hanging.
    ///
    /// Every message is checked before it is returned, so a fault in the shape of a reply fails the
    /// test that provoked it rather than the next one to look closely. This scaffolding once stayed
    /// green while the daemon sent a result that every strict client refused.
    pub fn recv(&mut self) -> Value {
        let mut line = String::new();
        let read = self.reader.read_line(&mut line).expect("read");
        assert!(read > 0, "the daemon closed the connection");
        let msg: Value =
            serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON: {line:?}: {e}"));
        well_formed(&msg);
        msg
    }

    /// The notifications parked on this connection so far. Reading them takes no mutable borrow, so a
    /// test can inspect them while it still holds the connection for something else.
    pub fn notifications(&self) -> &[Value] {
        &self.pub_notifications
    }

    /// Block - or after a bounded wait, panic - until a `notifications/resources/updated` for `uri`
    /// turns up, already-seen ones included, and return it. This asserts a push existed; it does not
    /// assume one.
    ///
    /// The message is parked as well as returned, so [`Conn::notifications`] stays a full record of
    /// what the daemon sent.
    pub fn expect_update(&mut self, uri: &str) -> Value {
        let subscriptions = self.subscriptions.clone();
        let names = |v: &Value| {
            if v["method"] != "notifications/resources/updated" || v["params"]["uri"] != uri {
                return false;
            }
            // A notification must say which subscription asked for it, or a client reading one channel
            // cannot tell two of them apart.
            let id = &v["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"];
            assert!(
                subscriptions.is_empty() || subscriptions.contains(id),
                "the update names no subscription of ours: {v}"
            );
            true
        };
        if let Some(seen) = self.pub_notifications.iter().find(|v| names(v)) {
            return seen.clone();
        }
        for _ in 0..50 {
            let msg = self.recv();
            let found = names(&msg);
            self.pub_notifications.push(msg);
            if found {
                return self.pub_notifications.last().expect("just pushed").clone();
            }
        }
        panic!("no update for {uri}");
    }
}

/// What must hold for every message the daemon writes, whichever protocol it serves.
fn well_formed(msg: &Value) {
    // A field that is optional in the schema must be absent, never null. `json!` renders `None` as
    // `null` rather than dropping the key, and a strict client refuses the whole message over one
    // such field - which reads as a dead server, with nothing to point at. Ours carry no null at all,
    // so any null is that fault.
    no_nulls(msg, "");

    // Every result of the newer protocol says what kind it is. A client uses it to tell a finished
    // answer from one that is asking for more input.
    #[cfg(feature = "modern")]
    if let Some(result) = msg.get("result") {
        assert_eq!(
            result["resultType"], "complete",
            "a result must name its kind: {msg}"
        );
    }
}

/// A result the specification makes cacheable must say how long it stays fresh and who may keep it.
///
/// A strict client refuses one that arrives without them, and the first time this was missed only a
/// real client noticed. Checking it here means the harness notices instead.
#[cfg(feature = "modern")]
fn cacheable(method: &str, msg: &Value) {
    const CACHEABLE: [&str; 6] = [
        "server/discover",
        "tools/list",
        "prompts/list",
        "resources/list",
        "resources/templates/list",
        "resources/read",
    ];
    if !CACHEABLE.contains(&method) || msg.get("result").is_none() {
        return;
    }
    assert!(
        msg["result"]["ttlMs"].as_u64().is_some(),
        "{method} must say how long its result stays fresh: {msg}"
    );
    assert!(
        matches!(
            msg["result"]["cacheScope"].as_str(),
            Some("public" | "private")
        ),
        "{method} must say who may keep its result: {msg}"
    );
}

/// The older protocol has no caching hints, so there is nothing to check.
#[cfg(not(feature = "modern"))]
fn cacheable(_method: &str, _msg: &Value) {}

fn no_nulls(v: &Value, path: &str) {
    match v {
        Value::Null => panic!("`{path}` is null; an optional field must be absent instead"),
        Value::Object(map) => {
            for (k, v) in map {
                no_nulls(v, &format!("{path}.{k}"));
            }
        }
        Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                no_nulls(v, &format!("{path}[{i}]"));
            }
        }
        _ => {}
    }
}
