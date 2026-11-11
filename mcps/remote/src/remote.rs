//! The far end of a pipe door: one remote MCP server, reached the way `mcp-remote` reaches it.
//!
//! A remote MCP server is usually one URL that takes a POST per message. The newer Streamable HTTP
//! transport answers a POST with either a JSON body or a stream of server-sent events, and may also
//! hold a GET stream open for messages it wants to push. The older transport is a pair: a GET stream
//! that first names a POST endpoint, then carries every reply, while the POST only says whether the
//! message was accepted.
//!
//! This module keeps the shape of the connection in [`State`] and does the HTTP in small functions.
//! Nothing here parses the MCP protocol. A message from the local client is forwarded byte for byte,
//! and a message from the far server is delivered compacted onto one line. That is what makes the
//! pipe transparent: the client meets the far server's era, capabilities, and tools, and this daemon
//! adds only the transport between them.
//!
//! Two things are remembered between messages, and both belong to the far server: its session id and
//! the protocol version it agreed to. They ride on the connection because a connection is the only
//! thing whose lifetime matches them. A new connection starts with no session, exactly as a new
//! `mcp-remote` process does.
//!
//! The connection is deliberately not pooled. A fresh [`Client`] per message costs one TLS handshake,
//! and it buys the property that a stale kept connection can never replay a non-idempotent
//! `tools/call`: the client can only retry a connection it opened itself, before anything was sent.
//!
//! When a server answers 401, [`oauth::after_refusal`] refreshes the token or, when there is nothing
//! it can refresh, opens the browser sign-in, as `mcp-remote` does. The message waits for it and is
//! then sent once more. A sign-in that fails comes back to the client as the answer to its request.
//!
//! When the local connection closes, a Streamable HTTP session is ended with a DELETE, which the
//! specification asks of a client that no longer needs one.

use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mcp::{Peer, PipeEnd, Value};
use net::http::{Client, Streamed, Url};

use crate::config::{self, Server, Transport};
use crate::oauth;

/// How long one message may wait for the far server's answer.
///
/// A tool call can legitimately run for minutes, and `mcp-remote` puts no deadline on it at all. This
/// is long enough for real work and short enough that a hung server releases the pipe's in-flight
/// slot eventually.
const ANSWER: Duration = Duration::from_secs(600);
/// How long the far server has to begin answering a request for a stream. Once bytes arrive, the
/// stream itself has no deadline: a quiet stream is not a broken one.
const OPEN: Duration = Duration::from_secs(60);
/// How long the DELETE that ends a session may take. Nobody waits for it, so it only bounds a thread.
const END: Duration = Duration::from_secs(10);
/// How many times in a row the push stream is reopened before it is left alone.
const PUSH_TRIES: u32 = 5;

/// Which of the two transports this connection settled on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Http,
    Sse,
}

/// What one pipe connection remembers about its far server.
#[derive(Default)]
struct State {
    /// How this connection reaches the server. `None` means `auto` has not decided yet.
    mode: Option<Mode>,
    /// The session id the far server issued, sent back on every request after the handshake.
    session: Option<String>,
    /// The protocol version the far server agreed to, sent as `MCP-Protocol-Version`.
    version: Option<String>,
    /// Where a legacy SSE connection posts its messages.
    endpoint: Option<Url>,
    /// The socket under a stream, so [`close`](Inner::close) can wake a blocked read.
    push: Option<TcpStream>,
    events: Option<TcpStream>,
    /// The last event id seen on the push stream, so a reconnect can resume where it stopped.
    last_event: Option<String>,
    /// Whether the push stream has already been started for this connection.
    pushing: bool,
    /// Why the legacy stream can carry no more replies, once it has ended.
    sse_dead: Option<String>,
    /// Set by [`close`](Inner::close), so a reconnecting loop stops promptly.
    closed: bool,
}

/// Why a message did not leave a reply.
enum Refusal {
    /// The server answered 404 or 405 to a POST: it may be one of the older SSE servers.
    NotImplemented(String),
    Failed(String),
}

impl Refusal {
    fn message(self) -> String {
        match self {
            Refusal::NotImplemented(why) | Refusal::Failed(why) => why,
        }
    }
}

impl From<Refusal> for String {
    fn from(refusal: Refusal) -> String {
        refusal.message()
    }
}

struct Inner {
    server: Server,
    url: Url,
    peer: Peer,
    state: Mutex<State>,
    /// Held while the legacy event stream is being opened, so two messages that arrive together
    /// cannot open two of them and leave one reader with no way to be stopped.
    opening: Mutex<()>,
}

/// The far end a pipe door builds. The connection loop shares it between the threads of the messages
/// it is carrying, so the state is behind an `Arc` and a mutex.
pub struct Remote {
    inner: Arc<Inner>,
}

impl PipeEnd for Remote {
    fn send(&self, message: &Value, line: &[u8]) -> Result<(), String> {
        self.inner.send(message, line)
    }

    fn close(&self) {
        self.inner.close();
    }
}

/// Build one far end for one connection to a server door.
pub fn connect(door: Option<&'static str>, peer: Peer) -> Result<Box<dyn PipeEnd>, String> {
    let name = door.ok_or("a pipe door needs a server name")?;
    let setup = config::setup()?;
    let server = setup
        .servers
        .into_iter()
        .find(|server| server.name == name)
        .ok_or_else(|| {
            format!(
                "no remote server named `{name}` is configured; add it on the admin door and run \
                 `cargo xtask install remote`"
            )
        })?;
    let url = server.parsed()?;
    let mode = match server.transport {
        Transport::Auto => None,
        Transport::Http => Some(Mode::Http),
        Transport::Sse => Some(Mode::Sse),
    };
    Ok(Box::new(Remote {
        inner: Arc::new(Inner {
            server,
            url,
            peer,
            state: Mutex::new(State {
                mode,
                ..State::default()
            }),
            opening: Mutex::new(()),
        }),
    }))
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|_| mcp::poisoned("the remote connection"))
    }

    /// Get a token to send again after a 401, refreshed or from a new sign-in. The sign-in stops
    /// waiting when the local client leaves.
    fn reauthorize(&self, used: Option<&str>, challenge: Option<&str>) -> Result<(), String> {
        let stop = || !self.peer.alive();
        oauth::after_refusal(&self.server, used, challenge, &stop).map(|_| ())
    }

    /// Forward one message, choosing the transport on the first one when the server is on `auto`.
    fn send(self: &Arc<Self>, message: &Value, line: &[u8]) -> Result<(), String> {
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        // A handshake starts a fresh session. The old id must not travel with it, or a server that
        // kept the old one would answer for a conversation the client has just restarted.
        if method == "initialize" {
            let mut state = self.lock();
            state.session = None;
            state.version = None;
        }

        let mode = self.lock().mode;
        match mode {
            Some(Mode::Http) => self
                .post_http(message, line, false)
                .map_err(Refusal::message)?,
            Some(Mode::Sse) => {
                // A server set to `sse` has no stream yet on its first message. `open_sse` returns
                // at once when the stream is already open.
                self.open_sse()?;
                self.post_sse(line, false)?
            }
            None => self.first(message, line)?,
        }

        if method == "notifications/initialized" {
            self.start_push();
        }
        Ok(())
    }

    /// The first message on an `auto` server: try the newer transport, and fall back when the server
    /// says it does not take a POST here.
    fn first(self: &Arc<Self>, message: &Value, line: &[u8]) -> Result<(), String> {
        match self.post_http(message, line, false) {
            Ok(()) => {
                self.lock().mode = Some(Mode::Http);
                Ok(())
            }
            Err(Refusal::NotImplemented(why)) => {
                // mcp-remote calls this `http-first`, and it is the same check: a server that answers
                // 404 or 405 to the POST is one that only speaks the older pair.
                match self.open_sse() {
                    Ok(()) => {
                        self.lock().mode = Some(Mode::Sse);
                        self.post_sse(line, false)
                    }
                    Err(sse) => Err(format!(
                        "`{}` answered a POST with 404 or 405 ({why}), and the SSE fallback failed: \
                         {sse}",
                        self.server.name
                    )),
                }
            }
            Err(failure) => Err(failure.message()),
        }
    }

    // ---- Streamable HTTP --------------------------------------------------------------------------

    /// Send one message to the Streamable HTTP endpoint.
    fn post_http(&self, message: &Value, line: &[u8], retried: bool) -> Result<(), Refusal> {
        let (session, version) = {
            let state = self.lock();
            (state.session.clone(), state.version.clone())
        };
        let session = match message.get("method").and_then(Value::as_str) {
            Some("initialize") => None,
            _ => session,
        };
        let token = oauth::access(&self.server.name).map_err(Refusal::Failed)?;
        let mut headers = self
            .headers(
                "application/json, text/event-stream",
                token.as_deref(),
                session.as_deref(),
                version.as_deref(),
            )
            .map_err(Refusal::Failed)?;
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));

        let mut client = Client::bare(&self.url).patient(ANSWER);
        let stream = match client.stream("POST", &self.url, &borrowed(&headers), Some(line)) {
            Ok(stream) => stream,
            Err(e) => {
                return Err(Refusal::Failed(format!(
                    "cannot send a message to `{}`: {e}",
                    self.server.name
                )));
            }
        };

        let status = stream.status();
        if status == 401 {
            let challenge = stream.header("www-authenticate").map(str::to_owned);
            drop(stream);
            return self.after_401(
                message,
                line,
                retried,
                token.as_deref(),
                challenge.as_deref(),
            );
        }
        if status == 404 && session.is_some() {
            // The server has forgotten the session. Starting another one needs a new handshake, and
            // only the client can send that, so tell it rather than pretending the message arrived.
            self.lock().session = None;
            return Err(Refusal::Failed(format!(
                "`{}` no longer knows this session; reconnect so it can start a new one",
                self.server.name
            )));
        }
        if matches!(status, 404 | 405) {
            return Err(Refusal::NotImplemented(format!(
                "the server answered {status} to a POST at {}",
                self.url.text()
            )));
        }
        if !(200..300).contains(&status) {
            let body = stream.read().map_err(|e| {
                Refusal::Failed(format!(
                    "cannot read the answer from `{}`: {e}",
                    self.server.name
                ))
            })?;
            return Err(Refusal::Failed(format!(
                "`{}` answered {status}: {}",
                self.server.name,
                snippet(&body.body)
            )));
        }

        // The session arrives on the handshake's answer. Some servers issue one later; adopting it
        // whenever it appears is harmless and keeps such a server working.
        if let Some(issued) = stream.header("mcp-session-id").map(str::to_owned) {
            self.lock().session = Some(issued);
        }

        let has_request = message.get("id").is_some() && message.get("method").is_some();
        // An accepted notification, or an accepted request with no body, says nothing to deliver.
        // Dropping the stream closes the connection, which is how this daemon avoids holding a kept
        // connection it will never reuse.
        if !has_request || matches!(status, 202 | 204) {
            return Ok(());
        }
        if stream.events() {
            stream.quiet().map_err(Refusal::Failed)?;
            return self.read_events(stream);
        }

        let response = stream.read().map_err(|e| {
            Refusal::Failed(format!(
                "cannot read the answer from `{}`: {e}",
                self.server.name
            ))
        })?;
        let kind = response
            .header("content-type")
            .unwrap_or("no content type")
            .to_owned();
        self.deliver_body(&response.body).map_err(|why| {
            Refusal::Failed(format!(
                "`{}` answered a {status} with `{kind}`, and {why}",
                self.server.name
            ))
        })
    }

    /// Try once more after a 401, with a refreshed token or one from a new sign-in.
    fn after_401(
        &self,
        message: &Value,
        line: &[u8],
        retried: bool,
        used: Option<&str>,
        challenge: Option<&str>,
    ) -> Result<(), Refusal> {
        if retried {
            return Err(Refusal::Failed(format!(
                "`{}` refused the new token as well",
                self.server.name
            )));
        }
        self.reauthorize(used, challenge).map_err(Refusal::Failed)?;
        self.post_http(message, line, true)
    }

    /// Deliver every message an event stream carries until the stream ends.
    fn read_events(&self, mut stream: Streamed) -> Result<(), Refusal> {
        loop {
            match stream.event() {
                Ok(Some(event)) => {
                    if is_message(&event.kind) && !self.deliver_event(&event.data) {
                        return Ok(());
                    }
                }
                Ok(None) => return Ok(()),
                Err(e) => {
                    return Err(Refusal::Failed(format!(
                        "the event stream from `{}`: {e}",
                        self.server.name
                    )));
                }
            }
        }
    }

    // ---- the older SSE pair -----------------------------------------------------------------------

    /// Open the event stream and wait for the endpoint it names.
    fn open_sse(self: &Arc<Self>) -> Result<(), String> {
        // One opener at a time, so two messages that start together cannot open two streams. The
        // state lock is not held across the network: `connect_sse` reads the version, which takes
        // the same lock, and the messages that arrive after the stream opens need it too.
        let _one = self
            .opening
            .lock()
            .unwrap_or_else(|_| mcp::poisoned("the event-stream opener"));
        {
            let state = self.lock();
            if let Some(why) = &state.sse_dead {
                return Err(why.clone());
            }
            if state.endpoint.is_some() {
                return Ok(());
            }
        }
        let (stream, endpoint, early) = self.connect_sse()?;
        let handle = stream
            .handle()
            .map_err(|e| format!("the event stream from `{}`: {e}", self.server.name))?;
        {
            let mut state = self.lock();
            state.endpoint = Some(endpoint);
            state.events = Some(handle);
        }

        for data in early {
            self.deliver_event(&data);
        }
        let inner = Arc::clone(self);
        std::thread::spawn(move || inner.read_sse(stream));
        Ok(())
    }

    /// The GET that opens a legacy event stream, up to the event that names the POST endpoint.
    ///
    /// Messages that arrive before the endpoint are returned rather than delivered, because the caller
    /// holds the connection's state lock and delivering one would ask for it again.
    fn connect_sse(&self) -> Result<(Streamed, Url, Vec<String>), String> {
        let mut retried = false;
        loop {
            let token = oauth::access(&self.server.name)?;
            let headers = self.headers(
                "text/event-stream",
                token.as_deref(),
                None,
                self.lock().version.as_deref(),
            )?;
            let mut client = Client::bare(&self.url).patient(OPEN);
            let mut stream = client
                .stream("GET", &self.url, &borrowed(&headers), None)
                .map_err(|e| {
                    format!("cannot open an event stream to `{}`: {e}", self.server.name)
                })?;
            let status = stream.status();
            if status == 401 {
                let challenge = stream.header("www-authenticate").map(str::to_owned);
                drop(stream);
                if retried {
                    return Err(format!(
                        "`{}` refused the new token as well",
                        self.server.name
                    ));
                }
                self.reauthorize(token.as_deref(), challenge.as_deref())?;
                retried = true;
                continue;
            }
            if !(200..300).contains(&status) {
                return Err(format!(
                    "`{}` answered {status} to the event-stream request",
                    self.server.name
                ));
            }
            if !stream.events() {
                return Err(format!(
                    "`{}` answered the event-stream request with `{}`, not `text/event-stream`",
                    self.server.name,
                    stream.header("content-type").unwrap_or("no content type")
                ));
            }

            let mut early = Vec::new();
            loop {
                match stream.event() {
                    Ok(Some(event)) => match event.kind.as_deref() {
                        Some("endpoint") => {
                            let endpoint = self.url.join(event.data.trim())?;
                            if endpoint.origin() != self.url.origin() {
                                return Err(format!(
                                    "`{}` named a message endpoint at {}, which is another server",
                                    self.server.name,
                                    endpoint.origin()
                                ));
                            }
                            stream.quiet()?;
                            return Ok((stream, endpoint, early));
                        }
                        kind if is_message(&kind.map(str::to_owned)) => {
                            early.push(event.data);
                        }
                        _ => {}
                    },
                    Ok(None) => {
                        return Err(format!(
                            "the event stream from `{}` ended before it named a message endpoint",
                            self.server.name
                        ));
                    }
                    Err(e) => {
                        return Err(format!("the event stream from `{}`: {e}", self.server.name));
                    }
                }
            }
        }
    }

    /// Deliver what the legacy stream carries until it ends.
    fn read_sse(self: Arc<Self>, mut stream: Streamed) {
        loop {
            match stream.event() {
                Ok(Some(event)) => {
                    if is_message(&event.kind) && !self.deliver_event(&event.data) {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    eprintln!("remote: the event stream from `{}`: {e}", self.server.name);
                    break;
                }
            }
        }
        let mut state = self.lock();
        state.events = None;
        if !state.closed {
            state.endpoint = None;
            state.sse_dead = Some(format!(
                "the event stream from `{}` has ended; reconnect so it can be opened again",
                self.server.name
            ));
        }
    }

    /// Send one message to a legacy server's POST endpoint. The answer arrives on the stream.
    fn post_sse(&self, line: &[u8], retried: bool) -> Result<(), String> {
        let (endpoint, version) = {
            let state = self.lock();
            if let Some(why) = &state.sse_dead {
                return Err(why.clone());
            }
            let endpoint = state
                .endpoint
                .clone()
                .ok_or_else(|| format!("`{}`: the event stream is not open", self.server.name))?;
            (endpoint, state.version.clone())
        };
        let token = oauth::access(&self.server.name)?;
        let mut headers = self.headers(
            "application/json",
            token.as_deref(),
            None,
            version.as_deref(),
        )?;
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));

        let mut client = Client::bare(&endpoint).patient(ANSWER);
        let response = client
            .request_bytes("POST", &endpoint, &borrowed(&headers), Some(line))
            .map_err(|e| format!("cannot send a message to `{}`: {e}", self.server.name))?;
        if response.status == 401 {
            if retried {
                return Err(format!(
                    "`{}` refused the new token as well",
                    self.server.name
                ));
            }
            self.reauthorize(token.as_deref(), response.header("www-authenticate"))?;
            return self.post_sse(line, true);
        }
        if !response.ok() {
            return Err(format!(
                "`{}` answered {}: {}",
                self.server.name,
                response.status,
                snippet(&response.body)
            ));
        }
        // A legacy server may answer the POST with something, but the client's reply comes on the
        // stream. Nothing in the body is a message to deliver.
        Ok(())
    }

    // ---- the push stream --------------------------------------------------------------------------

    /// Start the GET stream that carries what the far server says without being asked.
    ///
    /// Only the newer transport has one; the older one's stream is already open. It starts after
    /// `notifications/initialized`, which is when a server is ready to speak.
    fn start_push(self: &Arc<Self>) {
        {
            let mut state = self.lock();
            if state.mode != Some(Mode::Http) || state.pushing || state.closed {
                return;
            }
            state.pushing = true;
        }
        let inner = Arc::clone(self);
        std::thread::spawn(move || inner.push_loop());
    }

    fn push_loop(self: Arc<Self>) {
        let mut failures = 0u32;
        let mut wait = 1u64;
        loop {
            if self.lock().closed || !self.peer.alive() {
                self.lock().pushing = false;
                return;
            }
            match self.open_push() {
                Push::Unsupported => {
                    self.lock().pushing = false;
                    return;
                }
                Push::Auth(why) => {
                    self.note(&why);
                    self.lock().pushing = false;
                    return;
                }
                Push::Ended => {
                    failures = 0;
                    wait = 1;
                }
                Push::Failed(why) => {
                    failures += 1;
                    if failures >= PUSH_TRIES {
                        self.note(&format!("{why}; leaving the push stream closed"));
                        self.lock().pushing = false;
                        return;
                    }
                    self.note(&why);
                }
            }
            let until = Instant::now() + Duration::from_secs(wait);
            while Instant::now() < until {
                if self.lock().closed || !self.peer.alive() {
                    self.lock().pushing = false;
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            wait = (wait * 3 / 2).min(30);
        }
    }

    fn open_push(&self) -> Push {
        let (session, version, last_event) = {
            let state = self.lock();
            (
                state.session.clone(),
                state.version.clone(),
                state.last_event.clone(),
            )
        };
        let token = match oauth::access(&self.server.name) {
            Ok(token) => token,
            Err(e) => return Push::Failed(e),
        };
        let headers = match self.headers(
            "text/event-stream",
            token.as_deref(),
            session.as_deref(),
            version.as_deref(),
        ) {
            Ok(headers) => headers,
            Err(e) => return Push::Failed(e),
        };
        let mut headers = headers;
        if let Some(id) = &last_event {
            headers.push(("Last-Event-ID".to_owned(), id.clone()));
        }

        let mut client = Client::bare(&self.url).patient(OPEN);
        let mut stream = match client.stream("GET", &self.url, &borrowed(&headers), None) {
            Ok(stream) => stream,
            Err(e) => {
                return Push::Failed(format!(
                    "cannot open the push stream from `{}`: {e}",
                    self.server.name
                ));
            }
        };
        match stream.status() {
            200..=299 => {}
            // The push stream opens no browser. A request that meets the same 401 does that, and
            // the person is waiting for that request.
            401 => {
                return Push::Auth(format!(
                    "`{}` refused the push-stream request with 401",
                    self.server.name
                ));
            }
            405 => return Push::Unsupported,
            status => {
                return Push::Failed(format!(
                    "`{}` answered {status} to the push-stream request",
                    self.server.name
                ));
            }
        }
        if !stream.events() {
            return Push::Failed(format!(
                "`{}` answered the push-stream request with `{}`, not `text/event-stream`",
                self.server.name,
                stream.header("content-type").unwrap_or("no content type")
            ));
        }
        if let Err(e) = stream.quiet() {
            return Push::Failed(e);
        }
        match stream.handle() {
            Ok(handle) => self.lock().push = Some(handle),
            Err(e) => {
                return Push::Failed(format!("the push stream from `{}`: {e}", self.server.name));
            }
        }

        loop {
            match stream.event() {
                Ok(Some(event)) => {
                    if let Some(id) = event.id {
                        self.lock().last_event = Some(id);
                    }
                    if is_message(&event.kind) && !self.deliver_event(&event.data) {
                        self.lock().push = None;
                        return Push::Ended;
                    }
                }
                Ok(None) => {
                    self.lock().push = None;
                    return Push::Ended;
                }
                Err(e) => {
                    self.lock().push = None;
                    return Push::Failed(format!(
                        "the push stream from `{}`: {e}",
                        self.server.name
                    ));
                }
            }
        }
    }

    // ---- what every path shares -------------------------------------------------------------------

    /// The headers one request carries: the person's own, then the ones this daemon owns.
    ///
    /// A token replaces an `Authorization` the person set, which is also the order `mcp-remote` uses:
    /// the grant the server issued is the one that belongs on the wire.
    fn headers(
        &self,
        accept: &str,
        token: Option<&str>,
        session: Option<&str>,
        version: Option<&str>,
    ) -> Result<Vec<(String, String)>, String> {
        let mut headers = config::headers_for(&self.server.name)?;
        if let Some(token) = token {
            headers.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
            headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
        }
        headers.push(("Accept".to_owned(), accept.to_owned()));
        if let Some(session) = session {
            headers.push(("Mcp-Session-Id".to_owned(), session.to_owned()));
        }
        if let Some(version) = version {
            headers.push(("MCP-Protocol-Version".to_owned(), version.to_owned()));
        }
        Ok(headers)
    }

    /// Deliver a JSON body, which is one message or a batch. `Err` is for a body that is not JSON at
    /// all: the client would otherwise wait for a reply that no one can read.
    fn deliver_body(&self, body: &[u8]) -> Result<(), String> {
        let text = match std::str::from_utf8(body) {
            Ok(text) => text.trim(),
            Err(_) => return Err("its body is not UTF-8".to_owned()),
        };
        if text.is_empty() {
            return Ok(());
        }
        let value: Value =
            serde_json::from_str(text).map_err(|e| format!("its body is not JSON: {e}"))?;
        self.deliver_value(&value);
        Ok(())
    }

    /// Deliver the data of one server-sent event.
    fn deliver_event(&self, data: &str) -> bool {
        match serde_json::from_str::<Value>(data) {
            Ok(value) => self.deliver_value(&value),
            Err(e) => {
                eprintln!(
                    "remote: `{}` sent an event that is not JSON: {e}",
                    self.server.name
                );
                self.peer.alive()
            }
        }
    }

    fn deliver_value(&self, value: &Value) -> bool {
        self.watch(value);
        self.peer.deliver(value.to_string().as_bytes())
    }

    /// Keep the protocol version the far server agreed to, so later requests can name it.
    fn watch(&self, message: &Value) {
        let Some(version) = message
            .get("result")
            .and_then(|result| result.get("protocolVersion"))
            .and_then(Value::as_str)
        else {
            return;
        };
        self.lock().version = Some(version.to_owned());
    }

    /// Write a problem with the push stream to the journal.
    ///
    /// Only the journal: on a pipe, the client's log level goes to the far server, so this daemon has
    /// no level to send a log message under, and a message of its own would not be the far server's.
    fn note(&self, text: &str) {
        eprintln!("remote: `{}`: {text}", self.server.name);
    }

    /// The local connection has closed. Wake every blocked read, so no thread stays behind, and end
    /// the far server's session.
    fn close(self: &Arc<Self>) {
        let session = {
            let mut state = self.lock();
            state.closed = true;
            if let Some(handle) = state.push.take() {
                let _ = handle.shutdown(Shutdown::Both);
            }
            if let Some(handle) = state.events.take() {
                let _ = handle.shutdown(Shutdown::Both);
            }
            match state.mode {
                Some(Mode::Http) => state.session.take().map(|id| (id, state.version.clone())),
                _ => None,
            }
        };
        // The DELETE runs on its own thread, so a slow server cannot hold up the connection loop.
        // A server may answer 405, which means it ends sessions itself; nothing waits for the answer.
        if let Some((id, version)) = session {
            let inner = Arc::clone(self);
            std::thread::spawn(move || {
                let token = oauth::access(&inner.server.name).ok().flatten();
                let Ok(headers) = inner.headers(
                    "application/json",
                    token.as_deref(),
                    Some(&id),
                    version.as_deref(),
                ) else {
                    return;
                };
                let _ = Client::bare(&inner.url).patient(END).request_bytes(
                    "DELETE",
                    &inner.url,
                    &borrowed(&headers),
                    None,
                );
            });
        }
    }
}

/// What opening the push stream led to.
enum Push {
    /// The server offers no push stream, or says that with 405.
    Unsupported,
    /// The server refused the token, and no retry will fix that.
    Auth(String),
    /// The stream opened and then ended.
    Ended,
    /// The stream could not be opened, or failed while it was open.
    Failed(String),
}

/// Whether an event carries a JSON-RPC message. An event with no `event:` field is a `message`, which
/// is what the format says and what a server that omits the field means.
fn is_message(kind: &Option<String>) -> bool {
    kind.as_deref().is_none_or(|kind| kind == "message")
}

fn borrowed(headers: &[(String, String)]) -> Vec<(&str, &str)> {
    headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect()
}

/// The first line of an error body, short enough to show a person.
fn snippet(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let line = text.lines().next().unwrap_or("").trim();
    match line.chars().count() > 300 {
        true => format!("{}...", line.chars().take(300).collect::<String>()),
        false => line.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_event_with_no_kind_is_a_message_and_a_named_one_is_not() {
        assert!(is_message(&None));
        assert!(is_message(&Some("message".to_owned())));
        assert!(!is_message(&Some("endpoint".to_owned())));
    }

    /// A server that answers with a login page must not leave the caller waiting for a reply.
    #[test]
    fn a_body_that_is_not_json_is_an_error() {
        let value = json!({"a": 1});
        assert!(serde_json::from_str::<Value>(&value.to_string()).is_ok());
        assert!(serde_json::from_str::<Value>("<html>").is_err());
    }

    #[test]
    fn a_long_error_body_is_cut_to_one_short_line() {
        let body = format!("first line\n{}", "x".repeat(400));
        assert_eq!(snippet(body.as_bytes()), "first line");
        assert_eq!(
            snippet(&b"a".repeat(400)),
            format!("{}...", "a".repeat(300))
        );
    }
}
