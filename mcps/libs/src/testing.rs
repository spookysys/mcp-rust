//! Test scaffolding that drives a real daemon over a real socket.
//!
//! It lives in the lib because "start the binary and speak to it" is the same chore for every backend.
//! A test spawns the actual binary, connects to its socket, and speaks newline-delimited JSON-RPC - the
//! production path, with nothing faked - so a green test here means the real thing works. The one blind
//! spot is that this is a client of ours: it cannot see what a third-party client makes of the bytes,
//! which is what `cargo xtask verify` is for.
//!
//! ```text
//! let daemon = Daemon::start(env!("CARGO_BIN_EXE_demod"), "demo");
//! let mut conn = daemon.connect();          // or door("admin") for a named door
//! conn.open();
//! assert_eq!(conn.call("tools/call", json!({ "name": "read_all" }))["result"]["isError"], false);
//! ```

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use serde_json::{Value, json};

/// A directory for what one test binary keeps for its whole run, such as the settings that every
/// daemon in that run reads. Give the test's `env!("CARGO_TARGET_TMPDIR")` as `base`.
///
/// The name holds this process's id, so two runs at the same time do not share a directory. Nothing
/// removes it when the run ends, because a process runs no destructor for a static. So each call
/// removes the directories of `name` that earlier runs left, after their process has ended. At most
/// one directory per test binary stays in `target/` after a run.
pub fn run_dir(base: &str, name: &str) -> PathBuf {
    let base = Path::new(base);
    for entry in fs::read_dir(base).into_iter().flatten().flatten() {
        let file = entry.file_name();
        let pid = file
            .to_str()
            .and_then(|file| file.strip_prefix(name)?.strip_prefix('-'))
            .and_then(|pid| pid.parse::<u32>().ok());
        if let Some(pid) = pid
            && !Path::new("/proc").join(pid.to_string()).exists()
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    base.join(format!("{name}-{}", std::process::id()))
}

/// A spawned backend with its own sockets and its own runtime directory. Killed and cleaned up on drop.
pub struct Daemon {
    child: Child,
    name: String,
    /// The private `XDG_RUNTIME_DIR` this daemon was given, for a test that must hand a child process
    /// the same one.
    pub dir: PathBuf,
}

impl Daemon {
    /// Launch `bin` in its own private `XDG_RUNTIME_DIR`.
    ///
    /// The runtime directory is private on purpose, so a test never touches the daemon the developer has
    /// running. Clearing `LISTEN_FDS` and `LISTEN_PID` forces the daemon to bind its own sockets - the
    /// by-hand path, which the units do not use, so these tests are what keep it working. This does not
    /// wait for the daemon to come up; [`Daemon::door`] does, because a backend need not have a bare door
    /// for this to block on.
    pub fn start(bin: &str, name: &str) -> Daemon {
        Self::with_env(bin, name, &[])
    }

    /// Set variables on the child without changing the test process's environment.
    pub fn with_env(bin: &str, name: &str, vars: &[(&str, &std::path::Path)]) -> Daemon {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "mcp-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("a temp runtime dir");

        // The daemon's stderr goes to a file rather than the test's own: a test can then read the
        // journal lines the daemon wrote, and a quiet run stays quiet. Drop prints the file when
        // the test failed, so a backtrace still reaches the person.
        let log = fs::File::create(dir.join("stderr")).expect("a stderr file");
        let child = Command::new(bin)
            .envs(vars.iter().copied())
            .env("XDG_RUNTIME_DIR", &dir)
            .env_remove("LISTEN_FDS")
            .env_remove("LISTEN_PID")
            .stdin(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap_or_else(|e| panic!("cannot start {bin}: {e}"));

        Daemon {
            child,
            name: name.to_owned(),
            dir,
        }
    }

    /// Everything the daemon has written to stderr so far: its journal lines, and a backtrace if
    /// it panicked.
    pub fn stderr(&self) -> String {
        fs::read_to_string(self.dir.join("stderr")).unwrap_or_default()
    }

    /// Open a connection on a named door, waiting until the daemon accepts there.
    pub fn door(&self, suffix: &str) -> Conn {
        self.dial(&self.dir.join(format!("mcp-{}-{suffix}.sock", self.name)))
    }

    /// Open a connection on the bare door, for a backend that declares one.
    pub fn connect(&self) -> Conn {
        self.dial(&self.dir.join(format!("mcp-{}.sock", self.name)))
    }

    fn dial(&self, sock: &std::path::Path) -> Conn {
        dial(sock)
    }
}

/// Open a connection on a socket, waiting up to 5 s for something to accept there.
///
/// [`Daemon::door`] and [`Daemon::connect`] call this for a socket they just spawned; a program
/// that instead dials the daemon already running under this user's session - the one systemd
/// starts on the first real connection - calls it directly, with no [`Daemon`] involved at all.
pub fn dial(sock: &std::path::Path) -> Conn {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match UnixStream::connect(sock) {
            Ok(stream) => return Conn::on(stream),
            Err(e) => assert!(
                Instant::now() < deadline,
                "nothing accepted on {}: {e}",
                sock.display()
            ),
        }
        thread::sleep(Duration::from_millis(10));
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if thread::panicking() {
            eprint!("{}", self.stderr());
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// One connection to a daemon: the same thing an agent's `ncat` or a Cockpit page holds.
pub struct Conn {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: i64,
    pub_notifications: Vec<Value>,
    /// The subscriptions opened on this connection, so an update can be matched to one.
    subscriptions: Vec<Value>,
    /// Whether each request asks to be told about progress.
    progress: bool,
    /// The level each request asks to hear, on the newer protocol. The older one has already sent
    /// `logging/setLevel` by the time this is read.
    #[cfg_attr(not(feature = "modern"), allow(dead_code))]
    logging: Option<&'static str>,
    /// What the daemon said this door is for, kept from the handshake so a test can read it without
    /// naming a protocol. `None` when the door sent none.
    instructions: Option<String>,
    /// What the door said it can do, kept from the handshake for the same reason.
    capabilities: Value,
}

impl Conn {
    fn on(stream: UnixStream) -> Conn {
        // A deadlock in a backend must fail the test that met it, by name, rather than hang the
        // whole suite under the `Alone` mutex. A minute is far beyond any honest reply here. Set
        // before the clone, so both halves of the socket carry it.
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .expect("a read timeout");
        let reader = BufReader::new(stream.try_clone().expect("clone"));
        Conn {
            stream,
            reader,
            next_id: 0,
            pub_notifications: Vec::new(),
            subscriptions: Vec::new(),
            progress: false,
            logging: None,
            instructions: None,
            capabilities: Value::Null,
        }
    }

    /// Wait longer than the minute a connection allows by default.
    ///
    /// That minute is for a suite whose provider is a fake in the same process: anything slower is
    /// a deadlock, and failing by name beats hanging. A program that drives the daemon against a
    /// real provider needs the other rule - wait at least as long as the daemon itself will, or the
    /// client gives up on work that is still going and calls a slow answer a hang. A real video
    /// caption measured 62 seconds against the minute this replaces.
    pub fn patient(self, how_long: Duration) -> Conn {
        // Both halves: `recv` reads through the clone, and the two are set separately here rather
        // than relying on one following the other.
        for half in [&self.stream, self.reader.get_ref()] {
            half.set_read_timeout(Some(how_long))
                .expect("a read timeout");
        }
        self
    }

    /// The `instructions` this door sent when the connection opened.
    ///
    /// Each door may send its own, so this is the door's text, or the backend's when the door has
    /// none. [`Conn::open`] must have been called.
    pub fn instructions(&self) -> Option<&str> {
        self.instructions.as_deref()
    }

    /// The capabilities this door reported when the connection opened.
    ///
    /// Each door reports its own, so this is what a client would install handlers from.
    /// [`Conn::open`] must have been called.
    pub fn capabilities(&self) -> &Value {
        &self.capabilities
    }

    /// Ask to be told how far along each later call is.
    pub fn wants_progress(&mut self) {
        self.progress = true;
    }

    /// Ask to hear log records at this level or worse. The newer protocol carries the level on each
    /// request.
    #[cfg(feature = "modern")]
    pub fn wants_logs(&mut self, level: &'static str) {
        self.logging = Some(level);
    }

    /// The same, for the older protocol, which sets the level once with `logging/setLevel`.
    #[cfg(not(feature = "modern"))]
    pub fn wants_logs(&mut self, level: &'static str) {
        self.call("logging/setLevel", json!({ "level": level }));
    }

    /// Open the connection the way this build's protocol requires, and return how the daemon named
    /// itself as `{ name, version }`.
    ///
    /// A test says `open()` and stays free of the protocol era. The era-specific checks live here, so
    /// every test that opens a connection gets a real assertion about the version on the wire. This
    /// build calls `server/discover` and checks the daemon serves its version.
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
        self.instructions = reply["result"]["instructions"].as_str().map(str::to_owned);
        self.capabilities = reply["result"]["capabilities"].clone();
        reply["result"]["_meta"]["io.modelcontextprotocol/serverInfo"].clone()
    }

    /// The same, for the build that serves the `initialize` era: it handshakes, checks the echoed
    /// version, and sends `notifications/initialized`.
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
        self.instructions = reply["result"]["instructions"].as_str().map(str::to_owned);
        self.capabilities = reply["result"]["capabilities"].clone();
        reply["result"]["serverInfo"].clone()
    }

    /// Send a request and block until the reply with its id arrives. Any notification seen in between is
    /// parked for [`Conn::notifications`], never confused with the answer. The reply is checked for the
    /// caching fields its method must carry.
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

    /// Send a request under an id of the caller's choosing, without waiting for the reply.
    ///
    /// Each request carries whatever its protocol requires, added here, so a test never writes the
    /// metadata and cannot forget it. Use this when the test is about ids, or about two requests being
    /// live at once; use [`Conn::call`] otherwise.
    pub fn request(&mut self, id: i64, method: &str, mut params: Value) {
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

    /// Shorthand for `tools/call`, the request tests make most.
    pub fn tool(&mut self, name: &str, args: Value) -> Value {
        self.call("tools/call", json!({ "name": name, "arguments": args }))
    }

    /// The text of a tool reply, whether the tool succeeded or set `isError`.
    pub fn text(&mut self, name: &str, args: Value) -> String {
        let reply = self.tool(name, args);
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text in {reply}"))
            .to_owned()
    }

    /// Follow `nextCursor` to the end, the way a client does, and return every item. `field` is the
    /// list's name in the result: `tools`, `resources`, `prompts`, or `resourceTemplates`.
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

    /// Build a prompt and return the reply.
    pub fn prompt(&mut self, name: &str, args: Value) -> Value {
        self.call("prompts/get", json!({ "name": name, "arguments": args }))
    }

    /// Ask what could complete an argument part way typed. `reference` is `{"type":"ref/prompt",...}` or
    /// `{"type":"ref/resource",...}`.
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

    /// Every parked notification of one method seen on this connection so far.
    pub fn seen(&self, method: &str) -> Vec<&Value> {
        self.pub_notifications
            .iter()
            .filter(|v| v["method"] == method)
            .collect()
    }

    /// Read a resource and parse its text as JSON - the form a page consumes.
    pub fn resource(&mut self, uri: &str) -> Value {
        let reply = self.call("resources/read", json!({ "uri": uri }));
        let text = reply["result"]["contents"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text in {reply}"));
        serde_json::from_str(text).unwrap_or_else(|e| panic!("not JSON: {text:?}: {e}"))
    }

    /// Subscribe to the given URIs and return the subscription's id.
    ///
    /// A subscription stays open: its reply is the stream of notifications, so this blocks for the
    /// acknowledgment the daemon must send first, not for a response. The older protocol has no id and
    /// no acknowledgment, so its version returns `null`.
    #[cfg(feature = "modern")]
    pub fn watch(&mut self, uris: &[&str]) -> Value {
        self.listen(json!({ "resourceSubscriptions": uris }))
    }

    /// Ask to be told when this door's tool, resource or prompt list changes.
    ///
    /// The two eras opt in differently: the newer one names the lists on `subscriptions/listen`, the
    /// older one has the door's `listChanged` capability and no request to make. A test says this and
    /// stays free of the difference, the way [`Conn::open`] and [`Conn::wants_logs`] work.
    #[cfg(feature = "modern")]
    pub fn wants_list_changes(&mut self) {
        self.listen(json!({
            "toolsListChanged": true,
            "resourcesListChanged": true,
            "promptsListChanged": true,
        }));
    }

    /// Open one subscription and wait for the daemon to acknowledge it.
    #[cfg(feature = "modern")]
    fn listen(&mut self, notifications: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.request(
            id,
            "subscriptions/listen",
            json!({ "notifications": notifications }),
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

    /// The same, for the older protocol: subscribe to each URI by name, and return `null`.
    #[cfg(not(feature = "modern"))]
    pub fn watch(&mut self, uris: &[&str]) -> Value {
        for uri in uris {
            self.call("resources/subscribe", json!({ "uri": uri }));
        }
        Value::Null
    }

    /// The same, for the era with no such request: the door's `listChanged` capability is the opt-in,
    /// so there is nothing to send.
    #[cfg(not(feature = "modern"))]
    pub fn wants_list_changes(&mut self) {}

    /// End a subscription by cancelling the request that opened it, then round-trip a `ping`.
    ///
    /// A notification has no reply, so nothing here would otherwise say when the daemon had acted on it.
    /// The daemon handles a notification on the thread that reads the connection, before it reads the
    /// next line, so an answer to the `ping` proves the cancellation already happened.
    #[cfg(feature = "modern")]
    pub fn unwatch(&mut self, subscription: &Value, _uris: &[&str]) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": subscription },
        }));
        self.subscriptions.retain(|s| s != subscription);

        self.call("ping", json!({}));
    }

    /// The same, for the older protocol: unsubscribe from each URI by name.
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

    /// Force a round trip, then assert no update for `uri` arrived.
    ///
    /// The daemon writes every message for a connection through one writer, in order, so an update it
    /// had already decided to send would be on the socket before the reply to this request. Seeing the
    /// reply and no update is evidence, not a guess.
    pub fn expect_no_update(&mut self, uri: &str) {
        self.call("tools/list", json!({}));
        let seen: Vec<&Value> = self
            .seen("notifications/resources/updated")
            .into_iter()
            .filter(|v| v["params"]["uri"] == uri)
            .collect();
        assert!(
            seen.is_empty(),
            "an update for {uri} still arrived: {seen:?}"
        );
    }

    /// Close the write half, the way a one-shot pipe does when its input ends. The daemon still owes an
    /// answer to anything already sent, so the connection stays readable.
    pub fn done_sending(&mut self) {
        self.stream
            .shutdown(std::net::Shutdown::Write)
            .expect("shutdown the write half");
    }

    /// Write one message, with a trailing newline and nothing else added.
    pub fn send(&mut self, msg: &Value) {
        let mut line = msg.to_string().into_bytes();
        line.push(b'\n');
        self.stream.write_all(&line).expect("write");
    }

    /// Write bytes exactly as given, for a test about input the daemon cannot parse. Include the newline;
    /// nothing is added.
    pub fn send_raw(&mut self, bytes: &str) {
        self.stream.write_all(bytes.as_bytes()).expect("write");
    }

    /// Block for the next message. Panics if the daemon is dead, rather than hanging.
    ///
    /// Every message is checked before it is returned, so a malformed reply fails the test that
    /// provoked it, not the next one to look closely. This harness once stayed green while the daemon
    /// sent a result every strict client refused, which is what `well_formed` guards against now.
    pub fn recv(&mut self) -> Value {
        let mut line = String::new();
        let read = self
            .reader
            .read_line(&mut line)
            .unwrap_or_else(|e| panic!("no reply within 60 s (a deadlock in the daemon?): {e}"));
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

    /// Block, or after a bounded wait panic, until a `notifications/resources/updated` for `uri`
    /// arrives, and return it. Already-seen notifications count. Each update must name one of this
    /// connection's subscriptions, or a client reading one channel could not tell two of them apart.
    pub fn expect_update(&mut self, uri: &str) -> Value {
        let subscriptions = self.subscriptions.clone();
        let names = |v: &Value| {
            if v["method"] != "notifications/resources/updated" || v["params"]["uri"] != uri {
                return false;
            }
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
///
/// No optional field may be null: `json!` renders `None` as null, and a strict client refuses a whole
/// message over one such field, which reads as a dead server. And every result of the newer protocol
/// must name its kind, which a client uses to tell a finished answer from one asking for more input.
fn well_formed(msg: &Value) {
    match msg.as_object() {
        Some(fields) => {
            for (key, value) in fields {
                // The one null the protocol requires. JSON-RPC 2.0 says a reply to a message whose id
                // could not be read carries `"id": null`, so refusing it here would forbid the daemon's
                // correct answer to unparseable input, and no test could cover that path.
                if key == "id" && value.is_null() {
                    continue;
                }
                no_nulls(value, &mut format!(".{key}"));
            }
        }
        // A message that is not an object at all breaks more than this rule, but the walk still names
        // where, so keep the check total rather than passing what we did not expect.
        None => no_nulls(msg, &mut String::new()),
    }

    #[cfg(feature = "modern")]
    if let Some(result) = msg.get("result") {
        assert_eq!(
            result["resultType"], "complete",
            "a result must name its kind: {msg}"
        );
    }
}

/// A result the protocol makes cacheable must say how long it stays fresh and who may keep it.
///
/// A strict client refuses one that arrives without these, and the first time this was missing only a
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

/// Walk a message and panic at the first null, naming its path. An optional field must be absent.
fn no_nulls(v: &Value, path: &mut String) {
    match v {
        Value::Null => panic!("`{path}` is null; an optional field must be absent instead"),
        Value::Object(map) => {
            for (k, v) in map {
                let len = path.len();
                path.push('.');
                path.push_str(k);
                no_nulls(v, path);
                path.truncate(len);
            }
        }
        Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                let len = path.len();
                let _ = write!(path, "[{i}]");
                no_nulls(v, path);
                path.truncate(len);
            }
        }
        _ => {}
    }
}
