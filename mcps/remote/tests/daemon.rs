//! Integration tests for the remote backend, each driving the real binary over a real socket.
//!
//! The far server is a fake on loopback, and each test says which transport it speaks. What is tested
//! is the part this daemon owns: that a message reaches the far server unchanged, that the reply comes
//! back to the client that asked, that the older SSE pair is found when the newer transport is not
//! served, and that a server which asks for a sign-in says so in a sentence a person can act on.
//!
//! The keyring is not touched. `PATH` points at a fake `secret-tool` that stores nothing and finds
//! nothing, so a test run cannot leave a token in the developer's keyring or ask them to unlock it.
//! That also proves the shape a status card reads: no token is an ordinary state, not an error.
//!
//! Every daemon gets its own settings directory, passed to the child, so no test writes another's
//! file and the suite can run in parallel.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;
use std::{fs, thread};

use mcp::Value;
use mcp::json;
use mcp::testing::{Conn, Daemon};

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

// ---- a daemon set up for one fake server -----------------------------------------------------------

/// A daemon, its fake server, and the directories that keep them apart from every other test.
struct Setup {
    far: Far,
    daemon: Daemon,
    /// The settings file the daemon reads, so a test can see what a tool left there.
    settings: PathBuf,
    /// Where the fake `xdg-open` writes each URL the daemon asks it to open.
    opened: PathBuf,
}

impl Setup {
    /// Start a fake far server in `mode`, write one server into a fresh settings directory, and
    /// start the daemon against it.
    fn start(mode: Mode) -> Setup {
        Setup::reaching(mode, "auto")
    }

    /// The same, with the server set to one `transport`.
    fn reaching(mode: Mode, transport: &str) -> Setup {
        let far = Far::start(mode);
        let (config, settings) = paths("remote");
        let url = far.url();
        write_settings(&config, &settings, &[("fake", url.as_str(), transport)]);
        let opened = config.join("opened");

        let daemon = Daemon::with_env(
            env!("CARGO_BIN_EXE_remoted"),
            "remote",
            &[
                ("XDG_CONFIG_HOME", config.as_path()),
                ("PATH", bin_dir()),
                ("OPENED", opened.as_path()),
            ],
        );
        Setup {
            far,
            daemon,
            settings,
            opened,
        }
    }

    fn admin(&self) -> Conn {
        self.daemon.door("admin")
    }

    fn server(&self) -> Conn {
        self.daemon.door("fake")
    }
}

/// A settings directory and the file inside it, made fresh for one test.
fn paths(tag: &str) -> (PathBuf, PathBuf) {
    static NEXT: Mutex<u32> = Mutex::new(0);
    let n = {
        let mut next = NEXT.lock().expect("the counter");
        *next += 1;
        *next
    };
    let dir = std::env::temp_dir().join(format!("mcp-{tag}-test-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let settings = dir.join(format!("mcp-{tag}"));
    fs::create_dir_all(&settings).expect("a settings directory");
    (dir, settings.join("servers.json"))
}

/// Write a settings file as a person's `add_server` would leave it.
fn write_settings(root: &Path, file: &Path, servers: &[(&str, &str, &str)]) {
    let list: Vec<Value> = servers
        .iter()
        .map(|(name, url, transport)| {
            json!({ "name": name, "url": url, "transport": transport, "headers": false })
        })
        .collect();
    let text = json!({ "servers": list }).to_string();
    fs::create_dir_all(root.join("mcp-remote")).expect("the settings directory");
    fs::write(file, text).expect("the settings file");
}

/// A `PATH` with only a fake `secret-tool` and a fake `xdg-open`, so no test reaches the login
/// keyring or opens a browser on the developer's desktop.
///
/// `secret-tool` stores nothing and finds nothing, which is exactly the state of a server nobody has
/// signed in to. `xdg-open` writes the URL it was given to the file `$OPENED` names, which each test
/// sets for its own daemon. The directory is written once per test run: rewriting a script while
/// another test runs it fails with "text file busy".
fn bin_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mcp-remote-bin-{}", std::process::id()));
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
            let tool = dir.join(name);
            fs::write(&tool, script).expect("a fake tool");
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("an executable");
        }
        dir
    })
}

fn names(conn: &mut Conn) -> Vec<String> {
    conn.list_all("tools/list", "tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("a tool name").to_owned())
        .collect()
}

// ---- the pipe door ---------------------------------------------------------------------------------

/// A message reaches the far server, and the far server's answer reaches the client that asked.
///
/// The tool list is the far server's own: this daemon adds no tool of its own to a pipe door, which is
/// what makes the client meet the far server rather than a description of it.
#[test]
fn the_pipe_door_forwards_the_far_servers_tools_and_their_answers() {
    let setup = Setup::start(Mode::Http);
    let mut conn = setup.server();
    conn.open();

    assert_eq!(names(&mut conn), ["far_tool"]);
    let reply = conn.tool("far_tool", json!({}));
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(
        reply["result"]["content"][0]["text"], "the far server answered",
        "{reply}"
    );
}

/// The answer goes to the address the far server named on its stream, and the request to open that
/// stream is the GET a legacy server expects.
#[test]
fn a_server_that_takes_no_post_is_reached_over_the_older_sse_pair() {
    let setup = Setup::start(Mode::Sse);
    let mut conn = setup.server();
    conn.open();

    assert_eq!(names(&mut conn), ["far_tool"]);
    let reply = conn.tool("far_tool", json!({}));
    assert_eq!(
        reply["result"]["content"][0]["text"], "the far server answered",
        "{reply}"
    );

    let seen = setup.far.seen();
    assert!(
        seen.iter().any(|line| line == "POST /mcp"),
        "the fallback starts with the newer transport: {seen:?}"
    );
    assert!(
        seen.iter().any(|line| line == "GET /mcp"),
        "the older pair opens with a GET: {seen:?}"
    );
    assert!(
        seen.iter().any(|line| line == "POST /messages?session=abc"),
        "the message goes to the endpoint the stream named: {seen:?}"
    );
}

/// A 401 from a server that publishes no way to sign in becomes an answer to the request, not a hang,
/// and no browser is opened for a sign-in that cannot work.
#[test]
fn a_server_that_refuses_and_offers_no_sign_in_says_so() {
    let setup = Setup::start(Mode::Refuse);
    let mut conn = setup.server();
    // No `open`: the handshake is refused like everything else, and this test is about the answer a
    // failure carries.
    let reply = conn.call("tools/list", json!({}));
    let message = reply["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("a failed call carries a message: {reply}"));
    assert!(message.contains("needs a sign-in"), "{message}");
    assert!(message.contains("fake"), "{message}");
    assert!(!setup.opened.exists(), "a browser was opened");
}

/// Two messages in flight at once each get their own answer, and neither waits for the other.
#[test]
fn two_requests_at_once_each_get_their_own_reply() {
    let setup = Setup::start(Mode::Http);
    let mut conn = setup.server();
    conn.open();

    conn.request(101, "tools/list", json!({}));
    conn.request(102, "tools/list", json!({}));
    let mut ids = Vec::new();
    for _ in 0..2 {
        let msg = conn.recv();
        ids.push(msg["id"].as_i64().expect("an id"));
        assert!(msg["result"]["tools"].is_array(), "{msg}");
    }
    ids.sort_unstable();
    assert_eq!(ids, [101, 102]);
}

// ---- the admin door --------------------------------------------------------------------------------

/// The admin door reports the settings without contacting the server, and changing them is visible
/// at once because the settings are kept in memory as well as on disk.
#[test]
fn the_admin_door_lists_the_servers_and_adds_one() {
    let setup = Setup::start(Mode::Http);
    let mut admin = setup.admin();
    admin.open();

    let listed = admin.tool("list_servers", json!({}));
    let servers = listed["result"]["structuredContent"]["servers"]
        .as_array()
        .expect("a server list");
    assert_eq!(servers.len(), 1, "{listed}");
    assert_eq!(servers[0]["name"], "fake");
    assert_eq!(servers[0]["signed_in"], false);

    let added = admin.tool(
        "add_server",
        json!({ "name": "second", "url": "https://example.org/mcp" }),
    );
    assert_eq!(added["result"]["isError"], false, "{added}");
    let text = added["result"]["content"][0]["text"]
        .as_str()
        .expect("a message");
    assert!(text.contains("cargo xtask install remote"), "{text}");

    let listed = admin.tool("list_servers", json!({}));
    let text = listed["result"]["content"][0]["text"]
        .as_str()
        .expect("a message");
    assert!(text.contains("second"), "{text}");
}

/// A header set is a secret, so the settings carry only that it exists.
#[test]
fn a_header_set_is_stored_as_a_secret_and_reported_as_present() {
    let setup = Setup::start(Mode::Http);
    let mut admin = setup.admin();
    admin.open();

    let done = admin.tool(
        "set_headers",
        json!({ "name": "fake", "headers": { "X-Trace": "on" } }),
    );
    assert_eq!(done["result"]["isError"], false, "{done}");

    let listed = admin.tool("list_servers", json!({}));
    assert_eq!(
        listed["result"]["structuredContent"]["servers"][0]["headers"], true,
        "{listed}"
    );
}

/// The status card is built from settings, so it answers with a server that is down.
#[test]
fn the_status_card_reports_the_servers_without_contacting_them() {
    let setup = Setup::start(Mode::Http);
    let mut admin = setup.admin();
    admin.open();
    // A page reads the status resource; the fake is never asked, and the numbers come from the file.
    let status = admin.resource("mcp://status");
    let servers = status["servers"].as_array().expect("a server list");
    assert_eq!(servers.len(), 1, "{status}");
    assert_eq!(servers[0]["name"], "fake");
    assert_eq!(servers[0]["transport"], "auto");
}

/// A server added over the admin door keeps its settings on disk, which is what the next install
/// reads to write its socket.
#[test]
fn a_server_added_here_is_written_to_the_settings_file() {
    let setup = Setup::start(Mode::Http);
    let mut admin = setup.admin();
    admin.open();
    admin.tool(
        "add_server",
        json!({ "name": "written", "url": "https://example.org/mcp", "transport": "sse" }),
    );
    let text = fs::read_to_string(&setup.settings).expect("the settings file");
    assert!(text.contains("\"written\""), "{text}");
    assert!(text.contains("\"sse\""), "{text}");
}

/// A broken settings file is a refusal to start, not an empty setup.
#[test]
fn a_settings_file_that_does_not_parse_stops_the_daemon() {
    let (config, path) = paths("remote");
    fs::write(&path, "{ not json").expect("a broken file");
    let runtime = config.join("run");
    fs::create_dir_all(&runtime).expect("a runtime directory");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_remoted"))
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("PATH", bin_dir())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("the daemon starts");
    // A daemon that started anyway would never exit, so the wait has a limit and the child is
    // stopped when it runs out.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("the child state") {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            panic!("the daemon started with a settings file that does not parse");
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(2), "a misconfigured daemon exits 2");
    let mut said = String::new();
    child
        .stderr
        .take()
        .expect("stderr was piped")
        .read_to_string(&mut said)
        .expect("what it said");
    assert!(
        said.contains("servers.json"),
        "the message names the file: {said}"
    );
}

/// A server set to `sse` reaches the older pair at once, with no POST to the main address first.
#[test]
fn a_server_set_to_sse_opens_its_stream_before_the_first_message() {
    let setup = Setup::reaching(Mode::Sse, "sse");
    let mut conn = setup.server();
    conn.open();
    assert_eq!(names(&mut conn), ["far_tool"]);
    let seen = setup.far.seen();
    assert!(
        !seen.iter().any(|line| line == "POST /mcp"),
        "a server set to sse is not tried over Streamable HTTP: {seen:?}"
    );
}

/// The session id the far server issued goes back on each request, and closing the connection ends
/// the session with a DELETE that carries it.
#[test]
fn the_session_id_travels_back_and_a_closed_connection_ends_the_session() {
    let setup = Setup::start(Mode::Http);
    let mut conn = setup.server();
    conn.open();
    names(&mut conn);
    let heads = setup.far.heads();
    let listing = heads
        .iter()
        .find(|head| head.contains("\"tools/list\""))
        .expect("the tools/list request");
    assert!(
        listing.contains("mcp-session-id: fake-session"),
        "{listing}"
    );

    drop(conn);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !setup.far.seen().iter().any(|line| line == "DELETE /mcp") {
        assert!(
            std::time::Instant::now() < deadline,
            "no DELETE arrived: {:?}",
            setup.far.seen()
        );
        thread::sleep(Duration::from_millis(20));
    }
    let heads = setup.far.heads();
    let delete = heads
        .iter()
        .find(|head| head.starts_with("DELETE"))
        .expect("the DELETE");
    assert!(delete.contains("mcp-session-id: fake-session"), "{delete}");
}

// ---- signing in ------------------------------------------------------------------------------------

/// A message that meets a 401 runs the whole sign-in and then gets its answer, as `mcp-remote` does.
///
/// The fake `xdg-open` writes the authorization URL to a file. This test plays the browser: it reads
/// that URL and calls the callback with the code. A stray request comes first, as a browser may send
/// one, and the sign-in must ignore it rather than fail.
#[test]
fn a_message_that_meets_a_401_signs_in_and_then_gets_its_answer() {
    let setup = Setup::start(Mode::OAuth);
    let opened = setup.opened.clone();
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

    let mut conn = setup.server();
    conn.open();
    browser.join().expect("the browser");
    assert_eq!(names(&mut conn), ["far_tool"]);

    let seen = setup.far.seen();
    for step in ["POST /register", "POST /token"] {
        assert!(
            seen.iter().any(|line| line == step),
            "no `{step}`: {seen:?}"
        );
    }
    let heads = setup.far.heads();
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
