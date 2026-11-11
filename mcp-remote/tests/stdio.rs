//! Integration tests for `mcp-remote`, each driving the real binary through its standard input and
//! output, as an agent does.
//!
//! The far server is a fake on loopback, and each test says which transport it speaks. What is tested
//! is the part this program owns: that a message reaches the far server unchanged, that the reply comes
//! back, that each transport strategy finds the server it should, that a header from the command line
//! arrives with its variable filled in, and that a sign-in runs when a server asks for one.
//!
//! The keyring is not touched. `PATH` points at a fake `secret-tool` that stores nothing and finds
//! nothing, so a test run cannot leave a token in the developer's keyring or ask them to unlock it.
//! Every process gets its own runtime directory for its lock file, so the suite can run in parallel.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use std::{fs, thread};

use mcp::Value;
use mcp::json;

// ---- the fake far server ---------------------------------------------------------------------------

/// Which transport the fake answers on, or how it refuses.
#[derive(Clone, Copy)]
enum Mode {
    /// Streamable HTTP: a POST answers with JSON, and a GET says 405.
    Http,
    /// The older pair: a GET names a POST endpoint, and that POST answers 202 while the reply
    /// arrives on the stream.
    Sse,
    /// Every POST is refused with 401, and the server publishes no way to sign in.
    Refuse,
    /// Streamable HTTP behind OAuth: a POST without the token it issued answers 401, and the same
    /// server is its own authorization server, with discovery, registration, and a token endpoint.
    OAuth,
}

/// The one access token the OAuth fake issues, and the code it trades for it.
const TOKEN: &str = "fake-access-token";
const CODE: &str = "fake-code";

/// A remote MCP server on loopback, in whichever shape the test needs.
struct Far {
    port: u16,
    stop: Arc<AtomicBool>,
    /// Every request the fake received, as `METHOD path`, so a test can see what was sent.
    seen: Arc<Mutex<Vec<String>>>,
    /// The head and body of every request, for a test that checks a header or a form field.
    heads: Arc<Mutex<Vec<String>>>,
}

impl Far {
    fn start(mode: Mode) -> Far {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let port = listener.local_addr().expect("the bound address").port();
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let heads = Arc::new(Mutex::new(Vec::new()));
        let (events, inbox) = mpsc::channel::<String>();
        let inbox = Arc::new(Mutex::new(Some(inbox)));
        {
            let stop = Arc::clone(&stop);
            let seen = Arc::clone(&seen);
            let heads = Arc::clone(&heads);
            let events = events.clone();
            thread::spawn(move || {
                for incoming in listener.incoming() {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let Ok(stream) = incoming else { continue };
                    let log = Log {
                        seen: Arc::clone(&seen),
                        heads: Arc::clone(&heads),
                    };
                    let inbox = Arc::clone(&inbox);
                    let events = events.clone();
                    let stop = Arc::clone(&stop);
                    thread::spawn(move || serve(stream, mode, port, &log, &inbox, &events, &stop));
                }
            });
        }
        Far {
            port,
            stop,
            seen,
            heads,
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    /// The paths requested so far, in order.
    fn seen(&self) -> Vec<String> {
        self.seen.lock().expect("the request log").clone()
    }

    /// The head and body of every request so far, with header names in lowercase.
    fn heads(&self) -> Vec<String> {
        self.heads.lock().expect("the request log").clone()
    }
}

/// Where one connection of the fake writes what it received.
struct Log {
    seen: Arc<Mutex<Vec<String>>>,
    heads: Arc<Mutex<Vec<String>>>,
}

impl Drop for Far {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the blocking accept so the thread sees the flag and ends.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn serve(
    mut stream: TcpStream,
    mode: Mode,
    port: u16,
    log: &Log,
    inbox: &Mutex<Option<mpsc::Receiver<String>>>,
    events: &mpsc::Sender<String>,
    stop: &AtomicBool,
) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    while let Some((method, path, head, body)) = request(&mut reader) {
        log.seen
            .lock()
            .expect("the request log")
            .push(format!("{method} {path}"));
        log.heads
            .lock()
            .expect("the request log")
            .push(format!("{head}\n{}", String::from_utf8_lossy(&body)));
        let signed_in = head.contains(&format!("authorization: Bearer {TOKEN}"));
        // A real Streamable HTTP server answers 406 unless one Accept line names both types, so the
        // fake does too. A second Accept line from a default does not count.
        let accept: Vec<&str> = head
            .lines()
            .filter_map(|line| line.strip_prefix("accept: "))
            .collect();
        let streamable = accept.len() == 1
            && accept[0].contains("application/json")
            && accept[0].contains("text/event-stream");
        match mode {
            Mode::Http | Mode::OAuth if method == "POST" && path == "/mcp" && !streamable => {
                answer(&mut stream, 406, "text/plain", b"accept both types", &[]);
            }
            Mode::OAuth if method == "POST" && path == "/mcp" && !signed_in => {
                let challenge = format!(
                    "Bearer resource_metadata=\"http://127.0.0.1:{port}/.well-known/oauth-protected-resource/mcp\""
                );
                answer(
                    &mut stream,
                    401,
                    "text/plain",
                    b"sign in",
                    &[("WWW-Authenticate", challenge.as_str())],
                );
            }
            Mode::OAuth if path == "/.well-known/oauth-protected-resource/mcp" => {
                let document = json!({
                    "resource": format!("http://127.0.0.1:{port}/mcp"),
                    "authorization_servers": [format!("http://127.0.0.1:{port}")],
                });
                answer(
                    &mut stream,
                    200,
                    "application/json",
                    document.to_string().as_bytes(),
                    &[],
                );
            }
            Mode::OAuth if path == "/.well-known/oauth-authorization-server" => {
                let document = json!({
                    "issuer": format!("http://127.0.0.1:{port}"),
                    "authorization_endpoint": format!("http://127.0.0.1:{port}/authorize"),
                    "token_endpoint": format!("http://127.0.0.1:{port}/token"),
                    "registration_endpoint": format!("http://127.0.0.1:{port}/register"),
                });
                answer(
                    &mut stream,
                    200,
                    "application/json",
                    document.to_string().as_bytes(),
                    &[],
                );
            }
            Mode::OAuth if path == "/register" => {
                let document = json!({ "client_id": "fake-client" });
                answer(
                    &mut stream,
                    201,
                    "application/json",
                    document.to_string().as_bytes(),
                    &[],
                );
            }
            Mode::OAuth if path == "/token" => {
                let form = String::from_utf8_lossy(&body);
                match form.contains(&format!("code={CODE}")) && form.contains("code_verifier=") {
                    true => {
                        let document = json!({
                            "access_token": TOKEN,
                            "token_type": "Bearer",
                            "expires_in": 3600,
                        });
                        answer(
                            &mut stream,
                            200,
                            "application/json",
                            document.to_string().as_bytes(),
                            &[],
                        );
                    }
                    false => answer(
                        &mut stream,
                        400,
                        "application/json",
                        b"{\"error\":\"invalid_grant\"}",
                        &[],
                    ),
                }
            }
            Mode::OAuth if method == "DELETE" => answer(&mut stream, 200, "text/plain", b"", &[]),
            Mode::Refuse if method == "POST" => {
                answer(&mut stream, 401, "text/plain", b"a token is needed", &[]);
            }
            Mode::Sse if method == "GET" => {
                let Some(inbox) = inbox.lock().expect("the stream slot").take() else {
                    return;
                };
                if !open_stream(&mut stream) {
                    return;
                }
                for data in inbox {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let text = format!("event: message\ndata: {data}\n\n");
                    if stream.write_all(text.as_bytes()).is_err() || stream.flush().is_err() {
                        break;
                    }
                }
                return;
            }
            Mode::Sse if method == "POST" && path.starts_with("/messages") => {
                // The reply travels on the stream; the POST only says it was taken.
                if let Some(reply) = reply(&body) {
                    let _ = events.send(reply.to_string());
                }
                answer(&mut stream, 202, "text/plain", b"", &[]);
            }
            Mode::Sse => {
                // A POST to the main address is what the newer transport would take, and this server
                // does not. 404 is how it says so, and that is what the fallback looks for.
                answer(&mut stream, 404, "text/plain", b"no such transport", &[]);
            }
            Mode::Http | Mode::OAuth if method == "POST" => match reply(&body) {
                Some(reply) => answer(
                    &mut stream,
                    200,
                    "application/json",
                    reply.to_string().as_bytes(),
                    &[("Mcp-Session-Id", "fake-session")],
                ),
                None => answer(&mut stream, 202, "text/plain", b"", &[]),
            },
            Mode::Http | Mode::OAuth if method == "GET" => {
                // A Streamable HTTP server that offers no push stream says 405.
                answer(&mut stream, 405, "text/plain", b"no stream here", &[]);
            }
            _ => answer(&mut stream, 404, "text/plain", b"nothing here", &[]),
        }
    }
}

fn open_stream(stream: &mut TcpStream) -> bool {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n\
                event: endpoint\ndata: /messages?session=abc\n\n";
    stream.write_all(head.as_bytes()).is_ok() && stream.flush().is_ok()
}

/// Read one request: its method, its path, its head with header names in lowercase, and its body.
/// `None` when the peer closed the connection.
fn request(reader: &mut BufReader<TcpStream>) -> Option<(String, String, String, Vec<u8>)> {
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();

    let mut length = 0usize;
    let mut head = line.trim_end().to_owned();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        match line.split_once(':') {
            Some((name, value)) => head.push_str(&format!(
                "\n{}: {}",
                name.trim().to_ascii_lowercase(),
                value.trim()
            )),
            None => head.push_str(&format!("\n{line}")),
        }
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; length];
    if length > 0 {
        reader.read_exact(&mut body).ok()?;
    }
    Some((method, path, head, body))
}

fn answer(stream: &mut TcpStream, status: u16, kind: &str, body: &[u8], extra: &[(&str, &str)]) {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n",
        reason(status),
        body.len()
    );
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        _ => "Answer",
    }
}

/// The far server's answer to one message, or `None` for a notification.
///
/// `resultType` is sent with every result because the newer protocol requires it and the older one
/// ignores it, and this one fake has to pass both builds of the suite.
fn reply(body: &[u8]) -> Option<Value> {
    let message: Value = serde_json::from_slice(body).ok()?;
    let id = message.get("id")?.clone();
    let method = message.get("method")?.as_str()?;
    let params = message.get("params").cloned().unwrap_or(json!({}));
    let result = match method {
        "initialize" => json!({
            "protocolVersion": params.get("protocolVersion").cloned().unwrap_or(json!("2025-11-25")),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "fake-far", "version": "0" },
            "instructions": "a fake far server",
            "resultType": "complete",
        }),
        "server/discover" => json!({
            "supportedVersions": ["2026-07-28", "2025-11-25"],
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "fake-far", "version": "0" },
            "instructions": "a fake far server",
            "ttlMs": 0,
            "cacheScope": "private",
            "resultType": "complete",
            "_meta": {
                "io.modelcontextprotocol/serverInfo": { "name": "fake-far", "version": "0" },
            },
        }),
        "tools/list" => json!({
            "tools": [{
                "name": "far_tool",
                "description": "the far server's own tool",
                "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            }],
            "ttlMs": 0,
            "cacheScope": "private",
            "resultType": "complete",
        }),
        "tools/call" => json!({
            "content": [{ "type": "text", "text": "the far server answered" }],
            "isError": false,
            "ttlMs": 0,
            "cacheScope": "private",
            "resultType": "complete",
        }),
        other => json!({
            "code": -32601,
            "message": format!("the fake serves no `{other}`"),
        }),
    };
    match result.get("code") {
        Some(_) => Some(json!({ "jsonrpc": "2.0", "id": id, "error": result })),
        None => Some(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
    }
}

// ---- one mcp-remote process, as an agent starts it ------------------------------------------------

/// A running `mcp-remote`, its fake far server, and the files that keep it apart from other tests.
struct Proc {
    far: Far,
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<Value>,
    /// Where the fake `xdg-open` writes each URL this process asks it to open.
    opened: PathBuf,
    next_id: i64,
    /// The test's own directory, removed after the child is stopped.
    _scratch: Scratch,
}

impl Proc {
    /// Start a fake far server in `mode`, and `mcp-remote` against it with `args` after the URL.
    fn start(mode: Mode, args: &[&str]) -> Proc {
        let far = Far::start(mode);
        let mut command = Command::new(env!("CARGO_BIN_EXE_mcp-remote"));
        command.arg(far.url()).args(args);
        let (mut child, scratch) = spawn(command);
        let opened = scratch.0.join("opened");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout was piped");
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let value: Value = serde_json::from_str(&line).unwrap_or_else(|e| {
                    panic!("mcp-remote wrote a line that is not JSON ({e}): {line}")
                });
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        Proc {
            far,
            child,
            stdin,
            lines,
            opened,
            next_id: 0,
            _scratch: scratch,
        }
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("the input is open");
        writeln!(stdin, "{message}").expect("mcp-remote reads its input");
    }

    /// The next message from mcp-remote. A test that waits longer than this has found a hang.
    fn recv(&self) -> Value {
        self.lines
            .recv_timeout(Duration::from_secs(30))
            .expect("mcp-remote answered within 30 seconds")
    }

    /// Send a request and return its answer, skipping any notification in between.
    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let message = self.recv();
            if message["id"] == id {
                return message;
            }
        }
    }

    /// The handshake an agent makes first.
    fn open(&mut self) -> Value {
        let answer = self.call(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" },
            }),
        );
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        answer
    }

    fn names(&mut self) -> Vec<String> {
        let answer = self.call("tools/list", json!({}));
        answer["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("a tool list: {answer}"))
            .iter()
            .map(|tool| tool["name"].as_str().expect("a tool name").to_owned())
            .collect()
    }

    /// Close the input, as an agent does when it is done, and wait for the process to exit.
    fn finish(&mut self) -> ExitStatus {
        self.stdin = None;
        wait(&mut self.child)
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A directory of one test's own, under the temporary directory Cargo keeps in `target/`. It is
/// removed when the test ends, also when the test fails, so a test run leaves nothing behind.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Scratch {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("mcp-remote-test-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("a test directory");
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Start `command` the way an agent would, with the fake tools first on `PATH`, a runtime directory
/// of its own, and `KEY` set for the tests that fill in a header. The fake `xdg-open` writes to
/// `opened` in the returned directory.
fn spawn(mut command: Command) -> (Child, Scratch) {
    let scratch = Scratch::new();
    let child = command
        .env("PATH", bin_dir())
        .env("XDG_RUNTIME_DIR", &scratch.0)
        .env("OPENED", scratch.0.join("opened"))
        .env("KEY", "the-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("mcp-remote starts");
    (child, scratch)
}

/// Wait for a child to exit, and stop it if it does not within 10 seconds.
fn wait(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().expect("the child state") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("mcp-remote did not exit after its input closed");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// A `PATH` with only a fake `secret-tool` and a fake `xdg-open`, so no test reaches the login
/// keyring or opens a browser on the developer's desktop.
///
/// `secret-tool` stores nothing and finds nothing, which is exactly the state of a server nobody has
/// signed in to. `xdg-open` writes the URL it was given to the file `$OPENED` names, which each test
/// sets for its own process.
///
/// The directory has one fixed place in `target/`, so test runs do not pile up copies. Each script is
/// written under a temporary name and renamed into place. A run that is executing the old script
/// keeps it, because the rename replaces the name and not the file, and so no run meets "text file
/// busy".
fn bin_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        use std::os::unix::fs::PermissionsExt;
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("mcp-remote-bin");
        fs::create_dir_all(&dir).expect("a bin directory");
        for (name, script) in [
            (
                "secret-tool",
                "#!/bin/sh\nwhile read -r line; do :; done\nexit 0\n",
            ),
            (
                "xdg-open",
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$OPENED\"\n",
            ),
        ] {
            let fresh = dir.join(format!("{name}.{}", std::process::id()));
            fs::write(&fresh, script).expect("a fake tool");
            fs::set_permissions(&fresh, fs::Permissions::from_mode(0o755)).expect("an executable");
            fs::rename(&fresh, dir.join(name)).expect("the fake tool in place");
        }
        dir
    })
}

// ---- forwarding ------------------------------------------------------------------------------------

/// A message reaches the far server, and the far server's answer comes back. The tool list is the far
/// server's own: mcp-remote adds nothing between them.
#[test]
fn the_far_servers_tools_and_answers_come_back() {
    let mut proc = Proc::start(Mode::Http, &[]);
    proc.open();
    assert_eq!(proc.names(), ["far_tool"]);
    let reply = proc.call("tools/call", json!({ "name": "far_tool", "arguments": {} }));
    assert_eq!(
        reply["result"]["content"][0]["text"], "the far server answered",
        "{reply}"
    );
}

/// The default strategy, `http-first`, finds an older server: its POST to the main address answers
/// 404, so the GET opens the SSE pair and the message goes to the endpoint the stream named.
#[test]
fn a_server_that_takes_no_post_is_reached_over_the_older_sse_pair() {
    let mut proc = Proc::start(Mode::Sse, &[]);
    proc.open();
    assert_eq!(proc.names(), ["far_tool"]);
    let seen = proc.far.seen();
    for step in ["POST /mcp", "GET /mcp", "POST /messages?session=abc"] {
        assert!(
            seen.iter().any(|line| line == step),
            "no `{step}`: {seen:?}"
        );
    }
}

/// `sse-only` opens its stream before the first message and never tries Streamable HTTP.
#[test]
fn sse_only_opens_its_stream_before_the_first_message() {
    let mut proc = Proc::start(Mode::Sse, &["--transport", "sse-only"]);
    proc.open();
    assert_eq!(proc.names(), ["far_tool"]);
    let seen = proc.far.seen();
    assert!(!seen.iter().any(|line| line == "POST /mcp"), "{seen:?}");
}

/// `sse-first` tries the GET first, and falls back to Streamable HTTP when the server answers 405.
#[test]
fn sse_first_falls_back_to_streamable_http() {
    let mut proc = Proc::start(Mode::Http, &["--transport", "sse-first"]);
    proc.open();
    assert_eq!(proc.names(), ["far_tool"]);
    let seen = proc.far.seen();
    assert_eq!(
        seen.first().map(String::as_str),
        Some("GET /mcp"),
        "{seen:?}"
    );
}

/// Two messages in flight at once each get their own answer, and neither waits for the other.
#[test]
fn two_requests_at_once_each_get_their_own_reply() {
    let mut proc = Proc::start(Mode::Http, &[]);
    proc.open();
    for id in [101, 102] {
        proc.send(&json!({ "jsonrpc": "2.0", "id": id, "method": "tools/list" }));
    }
    let mut ids: Vec<i64> = (0..2)
        .map(|_| proc.recv()["id"].as_i64().expect("an id"))
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, [101, 102]);
}

/// A header from the command line reaches the server with its `${NAME}` filled in from the
/// environment, and the session id the server issued goes back on every later request.
#[test]
fn a_header_and_the_session_id_travel_with_each_request() {
    let mut proc = Proc::start(Mode::Http, &["--header", "X-Key: ${KEY}"]);
    proc.open();
    proc.names();
    let heads = proc.far.heads();
    let listing = heads
        .iter()
        .find(|head| head.contains("\"tools/list\""))
        .expect("the tools/list request");
    assert!(listing.contains("x-key: the-key"), "{listing}");
    assert!(
        listing.contains("mcp-session-id: fake-session"),
        "{listing}"
    );
}

/// The end of input does not drop an answer that is still owed, and the session is ended with a
/// DELETE before the process exits.
#[test]
fn the_end_of_input_keeps_owed_answers_and_ends_the_session() {
    let mut proc = Proc::start(Mode::Http, &[]);
    proc.open();
    proc.send(&json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/list" }));
    let status = proc.finish();
    assert!(status.success(), "{status}");
    assert_eq!(proc.recv()["id"], 7);
    let heads = proc.far.heads();
    let delete = heads
        .iter()
        .find(|head| head.starts_with("DELETE"))
        .unwrap_or_else(|| panic!("no DELETE: {:?}", proc.far.seen()));
    assert!(delete.contains("mcp-session-id: fake-session"), "{delete}");
}

/// A command line that cannot work stops at once and says why, rather than failing on the first
/// message. A header that needs a variable that is not set is the case that matters most.
#[test]
fn a_command_line_that_cannot_work_stops_at_once() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mcp-remote"));
    command.args([
        "https://example.org/mcp",
        "--header",
        "Authorization: Bearer ${MISSING}",
    ]);
    let (mut child, _scratch) = spawn(command);
    let status = wait(&mut child);
    assert_eq!(status.code(), Some(2));
    let mut said = String::new();
    child
        .stderr
        .take()
        .expect("stderr was piped")
        .read_to_string(&mut said)
        .expect("what it said");
    assert!(said.contains("MISSING"), "{said}");
}

// ---- signing in ------------------------------------------------------------------------------------

/// A 401 from a server that publishes no way to sign in becomes an answer to the request, not a hang,
/// and no browser is opened for a sign-in that cannot work.
#[test]
fn a_server_that_refuses_and_offers_no_sign_in_says_so() {
    let mut proc = Proc::start(Mode::Refuse, &[]);
    let reply = proc.call("tools/list", json!({}));
    let message = reply["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("a failed call carries a message: {reply}"));
    assert!(message.contains("needs a sign-in"), "{message}");
    assert!(!proc.opened.exists(), "a browser was opened");
}

/// A message that meets a 401 runs the whole sign-in and then gets its answer, as `mcp-remote` does.
///
/// The fake `xdg-open` writes the authorization URL to a file. This test plays the browser: it reads
/// that URL and calls the callback with the code. A stray request comes first, as a browser may send
/// one, and the sign-in must ignore it rather than fail.
#[test]
fn a_message_that_meets_a_401_signs_in_and_then_gets_its_answer() {
    let mut proc = Proc::start(Mode::OAuth, &[]);
    let opened = proc.opened.clone();
    let browser = thread::spawn(move || {
        let url = wait_for_line(&opened);
        let query = url.split_once('?').expect("a query").1;
        let param = |key: &str| {
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix(&format!("{key}=")))
                .map(percent_decode)
                .unwrap_or_else(|| panic!("no `{key}` in {url}"))
        };
        let redirect = param("redirect_uri");
        let state = param("state");
        assert_eq!(param("code_challenge_method"), "S256");
        let port: u16 = redirect
            .trim_start_matches("http://127.0.0.1:")
            .split('/')
            .next()
            .and_then(|port| port.parse().ok())
            .unwrap_or_else(|| panic!("a loopback redirect: {redirect}"));
        let stray = get(port, "/favicon.ico");
        assert!(stray.starts_with("HTTP/1.1 404"), "{stray}");
        let page = get(port, &format!("/callback?code={CODE}&state={state}"));
        assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    });

    proc.open();
    browser.join().expect("the browser");
    assert_eq!(proc.names(), ["far_tool"]);

    let seen = proc.far.seen();
    for step in ["POST /register", "POST /token"] {
        assert!(
            seen.iter().any(|line| line == step),
            "no `{step}`: {seen:?}"
        );
    }
    let heads = proc.far.heads();
    let listing = heads
        .iter()
        .find(|head| head.contains("\"tools/list\""))
        .expect("the tools/list request");
    assert!(
        listing.contains(&format!("authorization: Bearer {TOKEN}")),
        "{listing}"
    );
}

/// The first line of a file another process is writing, once it is there.
fn wait_for_line(path: &Path) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && let Some(line) = text.lines().next()
        {
            return line.to_owned();
        }
        assert!(std::time::Instant::now() < deadline, "nothing was opened");
        thread::sleep(Duration::from_millis(20));
    }
}

/// One GET to a loopback port, and the whole answer.
fn get(port: u16, path: &str) -> String {
    let mut sock = TcpStream::connect(("127.0.0.1", port)).expect("the callback port");
    sock.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("a timeout");
    write!(
        sock,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
    )
    .expect("the request");
    let mut answer = String::new();
    let _ = sock.read_to_string(&mut answer);
    answer
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).expect("hex");
                out.push(u8::from_str_radix(hex, 16).expect("a byte"));
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).expect("UTF-8")
}
