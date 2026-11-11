//! The OAuth a remote MCP server may ask for.
//!
//! A remote server usually answers 401 and names the authorization server it trusts; the client then
//! registers itself, sends the person through a browser, and comes back with a token. This module does
//! that once per server and refreshes the token afterwards without involving anybody.
//!
//! The shapes are the four RFCs the flow is made of: 9728 for the resource metadata that names the
//! authorization server, 8414 for that server's own settings, 7591 for the registration, and 7636 for
//! the PKCE that protects the code on its way back through the browser. RFC 8707 rides along as the
//! `resource` parameter, so a token issued for one server cannot be replayed at another.
//!
//! Two values are secrets and live in the keyring: the token, and the client registration when the
//! server issued a client secret. A registration without a secret is not sensitive, but it belongs
//! with the token it was made for, and keeping the pair together is one rule instead of two.
//!
//! A sign-in starts in one of two ways, as in `mcp-remote`. A message that meets a 401 with no token
//! that can be refreshed opens the browser, and the message waits until the person is back. The
//! `authorize` tool does the same from the Cockpit page. Both take [`SIGNING`], so several connections
//! that meet a 401 together open one browser tab, and the others use the token it brings back.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mcp::{Value, json, secret};
use net::http::{self, Client, Url};
use net::{b64, hash};

use crate::config;

/// How long a person has to finish the sign-in before the callback listener gives up.
const SIGN_IN: Duration = Duration::from_secs(300);
/// How long a discovery request may take. A server that answers nothing is not one to wait on.
const DISCOVER: Duration = Duration::from_secs(15);

/// An access token and what is needed to renew it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub access: String,
    pub refresh: Option<String>,
    /// Unix seconds. `None` when the server did not say, and then the token is used until a 401.
    pub expires_at: Option<i64>,
    pub scope: Option<String>,
    pub token_type: String,
}

/// The registration this daemon made with one authorization server.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ClientInfo {
    client_id: String,
    client_secret: Option<String>,
    redirect_uri: String,
    token_endpoint: String,
    authorization_endpoint: String,
    registration_endpoint: Option<String>,
    resource: Option<String>,
    scope: Option<String>,
}

/// What a server's discovery documents say, once joined.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Found {
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    resource: Option<String>,
    scope: Option<String>,
}

/// The tokens read so far, so a call does not spawn `secret-tool` for every message.
static TOKENS: Mutex<Option<HashMap<String, Option<Token>>>> = Mutex::new(None);
/// One refresh at a time. Two calls that meet a 401 together must not both spend the refresh token,
/// because a server may rotate it and the second exchange would fail with the first one's token.
static REFRESHING: Mutex<()> = Mutex::new(());
/// One browser sign-in at a time, for every server. Two at once would bind two callback listeners and
/// open two tabs, and the person could finish them in either order.
static SIGNING: Mutex<()> = Mutex::new(());

/// Tell a page whether there is a token, without reading it.
pub fn present(name: &str) -> Result<bool, String> {
    secret::present(config::SERVICE, &config::account(name, "oauth"))
}

/// The access token to send, refreshed when it is near its end.
pub fn access(name: &str) -> Result<Option<String>, String> {
    let Some(token) = cached(name)? else {
        return Ok(None);
    };
    if fresh(&token) {
        return Ok(Some(token.access));
    }
    match token.refresh.is_some() {
        true => Ok(Some(renewed(name, &token.access)?)),
        // Expired and not renewable. The caller sends no token, the server answers 401, and the
        // message it gives the person says to sign in again.
        false => Ok(None),
    }
}

/// A new access token after `rejected` was refused, or the current one when another call already
/// replaced it.
pub fn renewed(name: &str, rejected: &str) -> Result<String, String> {
    let _one = mcp::lock(&REFRESHING, "the OAuth refresh");
    let Some(token) = cached(name)? else {
        return Err(format!(
            "`{name}` is not signed in; open the Cockpit page and use `authorize`"
        ));
    };
    if token.access != rejected && fresh(&token) {
        return Ok(token.access);
    }
    let Some(info) = load_client(name)? else {
        return Err(format!(
            "`{name}` is not signed in; open the Cockpit page and use `authorize`"
        ));
    };
    let Some(refresh) = token.refresh.clone() else {
        clear_token(name)?;
        return Err(format!(
            "the token for `{name}` has expired and cannot be refreshed; sign in again"
        ));
    };

    let mut form = vec![
        ("grant_type".to_owned(), "refresh_token".to_owned()),
        ("refresh_token".to_owned(), refresh.clone()),
        ("client_id".to_owned(), info.client_id.clone()),
    ];
    if let Some(secret) = &info.client_secret {
        form.push(("client_secret".to_owned(), secret.clone()));
    }
    if let Some(resource) = &info.resource {
        form.push(("resource".to_owned(), resource.clone()));
    }
    // RFC 6749 section 6: repeat the scope that was granted, never one the person did not grant.
    if let Some(scope) = token.scope.clone().or_else(|| info.scope.clone()) {
        form.push(("scope".to_owned(), scope));
    }

    let response = post_form(&info.token_endpoint, &form)?;
    // RFC 6749 section 5.2: a refused grant is 400 (`invalid_grant`) or 401 (`invalid_client`), and
    // only then is the refresh token spent. Any other status is trouble at the server, so the token
    // stays, and the next message tries the refresh again.
    if matches!(response.status, 400 | 401) {
        clear_token(name)?;
        return Err(format!(
            "the token server refused the refresh ({}); sign in to `{name}` again",
            response.status
        ));
    }
    if !response.ok() {
        return Err(format!(
            "the token server answered {} to a refresh for `{name}`: {}",
            response.status,
            snippet(&response.text())
        ));
    }
    let mut next = parse_token(&response)?;
    if next.refresh.is_none() {
        next.refresh = Some(refresh);
    }
    save_token(name, &next)?;
    Ok(next.access)
}

/// The token to send again after the server refused one with 401.
///
/// `rejected` is the token that was sent, or `None` when there was none, and `challenge` is the
/// 401's `WWW-Authenticate` header. A refresh comes first. When the server refuses the grant, or
/// there is nothing to refresh, the browser sign-in runs and the caller waits for it. A refresh that
/// failed for another reason keeps the token and returns the error: a server that is down for a
/// moment is no reason to send the person through the browser again.
pub fn after_refusal(
    server: &config::Server,
    rejected: Option<&str>,
    challenge: Option<&str>,
    stop: &dyn Fn() -> bool,
) -> Result<String, String> {
    if let Some(rejected) = rejected {
        match renewed(&server.name, rejected) {
            Ok(token) => return Ok(token),
            Err(e) if cached(&server.name)?.is_some() => return Err(e),
            Err(_) => {}
        }
    }
    let _one = mcp::lock(&SIGNING, "the OAuth sign-in");
    // Another connection may have signed in while this one waited for the lock.
    if let Some(token) = cached(&server.name)?
        && Some(token.access.as_str()) != rejected
        && fresh(&token)
    {
        return Ok(token.access);
    }
    sign_in(server, challenge, stop)
        .map_err(|e| format!("`{}` needs a sign-in, and it failed: {e}", server.name))?;
    cached(&server.name)?
        .map(|token| token.access)
        .ok_or_else(|| format!("the sign-in to `{}` kept no token", server.name))
}

/// Run the whole sign-in for one server from the `authorize` tool, and keep what it returns.
pub fn authorize(server: &config::Server, stop: &dyn Fn() -> bool) -> Result<String, String> {
    let _one = mcp::lock(&SIGNING, "the OAuth sign-in");
    sign_in(server, None, stop)?;
    Ok(format!(
        "Signed in to `{}`. Its tools are reachable through `mcp-remote-{}.sock`.",
        server.name, server.name
    ))
}

/// The browser sign-in itself. The caller holds [`SIGNING`].
///
/// The listener waits for the redirect for up to [`SIGN_IN`]. `stop` is asked between polls, so a
/// cancelled call or a client that left ends the wait without leaving the listener behind.
fn sign_in(
    server: &config::Server,
    challenge: Option<&str>,
    stop: &dyn Fn() -> bool,
) -> Result<(), String> {
    let url = server.parsed()?;
    let found = discover(&url, challenge)?;
    let (listener, port) = bind(port_for(&server.name))?;
    let redirect = format!("http://127.0.0.1:{port}/callback");

    // Keep the registration when it still points at this listener and this token endpoint. A changed
    // port means a changed redirect_uri, and a server may refuse a code sent to one it never saw.
    let info = match load_client(&server.name)? {
        Some(info)
            if info.redirect_uri == redirect && info.token_endpoint == found.token_endpoint =>
        {
            info
        }
        _ => {
            let info = register(&found, &redirect)?;
            save_client(&server.name, &info)?;
            info
        }
    };

    let verifier = b64::encode_url(&random(32)?);
    let challenge = b64::encode_url(&sha256(&verifier)?);
    let state = b64::encode_url(&random(16)?);

    let mut query = vec![
        ("response_type".to_owned(), "code".to_owned()),
        ("client_id".to_owned(), info.client_id.clone()),
        ("redirect_uri".to_owned(), redirect.clone()),
        ("code_challenge".to_owned(), challenge),
        ("code_challenge_method".to_owned(), "S256".to_owned()),
        ("state".to_owned(), state.clone()),
    ];
    if let Some(scope) = &info.scope {
        query.push(("scope".to_owned(), scope.clone()));
    }
    if let Some(resource) = &info.resource {
        query.push(("resource".to_owned(), resource.clone()));
    }
    let at = join_query(&found.authorization_endpoint, &query);

    // The journal is where a person looks when a browser did not open, so the URL is written there
    // before the attempt. It is not a secret: it is one half of a PKCE exchange.
    eprintln!("remote: sign in to {} at {at}", server.name);
    open(&at);

    let code = wait_for_code(&listener, &state, stop)?;

    let mut form = vec![
        ("grant_type".to_owned(), "authorization_code".to_owned()),
        ("code".to_owned(), code),
        ("redirect_uri".to_owned(), redirect),
        ("client_id".to_owned(), info.client_id.clone()),
        ("code_verifier".to_owned(), verifier),
    ];
    if let Some(secret) = &info.client_secret {
        form.push(("client_secret".to_owned(), secret.clone()));
    }
    if let Some(resource) = &info.resource {
        form.push(("resource".to_owned(), resource.clone()));
    }
    let response = post_form(&info.token_endpoint, &form)?;
    if !response.ok() {
        return Err(format!(
            "the token endpoint answered {}: {}",
            response.status,
            snippet(&response.text())
        ));
    }
    let token = parse_token(&response)?;
    save_token(&server.name, &token)
}

/// Forget the token for one server. The registration stays, so signing in again asks for less.
pub fn clear_token(name: &str) -> Result<(), String> {
    if let Some(cache) = &mut *mcp::lock(&TOKENS, "the OAuth tokens") {
        cache.insert(name.to_owned(), None);
    }
    secret::clear(config::SERVICE, &config::account(name, "oauth"))
}

// ---- discovery ------------------------------------------------------------------------------------

/// Read the resource metadata and the authorization server settings, and join what this flow needs.
///
/// `challenge` is the `WWW-Authenticate` header of the 401 that started the sign-in, when there was
/// one. It can name where the resource metadata is.
fn discover(url: &Url, challenge: Option<&str>) -> Result<Found, String> {
    let meta = resource_metadata(url, challenge)?;
    let issuer = meta
        .as_ref()
        .and_then(|m| m.get("authorization_servers"))
        .and_then(Value::as_array)
        .and_then(|servers| servers.first())
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| url.origin());
    let issuer_url = Url::parse(&issuer)?;
    let document = authorization_metadata(&issuer_url)?;

    let authorization_endpoint = text(&document, "authorization_endpoint")?;
    let token_endpoint = text(&document, "token_endpoint")?;
    let registration_endpoint = document
        .get("registration_endpoint")
        .and_then(Value::as_str)
        .map(str::to_owned);
    // The authorization server's list is the one its registration and token endpoints agree on. The
    // resource's list is a fallback for a server that publishes only there.
    let scope = supported_scopes(&document).or_else(|| meta.as_ref().and_then(supported_scopes));
    let resource = meta
        .as_ref()
        .and_then(|m| m.get("resource"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    Ok(Found {
        authorization_endpoint,
        token_endpoint,
        registration_endpoint,
        resource,
        scope,
    })
}

fn supported_scopes(document: &Value) -> Option<String> {
    let list = document.get("scopes_supported")?.as_array()?;
    let joined = list
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    (!joined.is_empty()).then_some(joined)
}

/// RFC 9728: the metadata that names the authorization server.
///
/// The address named in a 401's challenge comes first, because RFC 9728 section 5.1 tells a client to
/// use it when it is there. Then the well-known path for this resource, then the one at the origin.
/// When there is no 401 at hand, as for the `authorize` tool, one GET asks for a challenge at the end.
/// `None` means the server published no metadata, and the origin is taken as the issuer.
fn resource_metadata(url: &Url, challenge: Option<&str>) -> Result<Option<Value>, String> {
    if let Some(at) = challenge.and_then(resource_metadata_url)
        && let Some(document) = get_json(&Url::parse(&at)?)?
    {
        return Ok(Some(document));
    }
    let path = url
        .path
        .split('?')
        .next()
        .unwrap_or("/")
        .trim_end_matches('/');
    if !path.is_empty() && path != "/" {
        let at = Url {
            path: format!("/.well-known/oauth-protected-resource{path}"),
            ..url.clone()
        };
        if let Some(document) = get_json(&at)? {
            return Ok(Some(document));
        }
    }
    let at = Url {
        path: "/.well-known/oauth-protected-resource".to_owned(),
        ..url.clone()
    };
    if let Some(document) = get_json(&at)? {
        return Ok(Some(document));
    }

    if challenge.is_some() {
        return Ok(None);
    }
    // The read stops at the head: a Streamable HTTP server can answer this GET with a stream that
    // never ends, and only the header is wanted.
    let mut client = Client::bare(url).patient(DISCOVER);
    let stream = match client.stream(
        "GET",
        url,
        &[("Accept", "application/json, text/event-stream")],
        None,
    ) {
        Ok(stream) => stream,
        Err(_) => return Ok(None),
    };
    let challenge = stream.header("www-authenticate").map(str::to_owned);
    drop(stream);
    let Some(challenge) = challenge else {
        return Ok(None);
    };
    let Some(at) = resource_metadata_url(&challenge) else {
        return Ok(None);
    };
    get_json(&Url::parse(&at)?)
}

/// RFC 8414: the authorization server's own settings. The path-aware spelling comes first, because
/// an issuer with a path such as `/tenant` keeps that path inside the well-known URL.
fn authorization_metadata(issuer: &Url) -> Result<Value, String> {
    let path = issuer
        .path
        .split('?')
        .next()
        .unwrap_or("/")
        .trim_end_matches('/');
    let mut candidates = Vec::new();
    for base in [
        "/.well-known/oauth-authorization-server",
        "/.well-known/openid-configuration",
    ] {
        if !path.is_empty() && path != "/" {
            candidates.push(format!("{base}{path}"));
        }
        candidates.push(base.to_owned());
    }
    for path in candidates {
        let at = Url {
            path,
            ..issuer.clone()
        };
        if let Some(document) = get_json(&at)? {
            return Ok(document);
        }
    }
    Err(format!(
        "{} does not publish how to sign in to it",
        issuer.origin()
    ))
}

fn get_json(url: &Url) -> Result<Option<Value>, String> {
    let mut client = Client::bare(url).patient(DISCOVER);
    let response = client.request("GET", url, &[("Accept", "application/json")], None)?;
    match response.status {
        404 => Ok(None),
        200..=299 => serde_json::from_slice(&response.body)
            .map(Some)
            .map_err(|e| format!("{} is not JSON: {e}", url.text())),
        status => Err(format!("{} answered {status}", url.text())),
    }
}

/// The quoted `resource_metadata` value in a `WWW-Authenticate: Bearer ...` header.
fn resource_metadata_url(header: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let at = lower.find("resource_metadata=")?;
    let rest = header[at + "resource_metadata=".len()..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

/// RFC 7591: ask the authorization server to register this daemon as a client.
fn register(found: &Found, redirect: &str) -> Result<ClientInfo, String> {
    let endpoint = found.registration_endpoint.as_deref().ok_or(
        "the server offers no dynamic client registration, and this build sets no client id by hand",
    )?;
    let at = Url::parse(endpoint)?;
    let mut body = json!({
        "client_name": "mcp-remote (mcp-rust)",
        "redirect_uris": [redirect],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    if let Some(scope) = &found.scope {
        body["scope"] = json!(scope);
    }
    let mut client = Client::bare(&at).patient(DISCOVER);
    let response = client.request(
        "POST",
        &at,
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        Some(&body.to_string()),
    )?;
    if !response.ok() {
        return Err(format!(
            "the registration endpoint answered {}: {}",
            response.status,
            snippet(&response.text())
        ));
    }
    let answer: Value = serde_json::from_slice(&response.body)
        .map_err(|e| format!("the registration answer is not JSON: {e}"))?;
    let client_id = answer
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or("the registration answer names no client id")?;
    Ok(ClientInfo {
        client_id: client_id.to_owned(),
        client_secret: answer
            .get("client_secret")
            .and_then(Value::as_str)
            .map(str::to_owned),
        redirect_uri: redirect.to_owned(),
        token_endpoint: found.token_endpoint.clone(),
        authorization_endpoint: found.authorization_endpoint.clone(),
        registration_endpoint: found.registration_endpoint.clone(),
        resource: found.resource.clone(),
        scope: found.scope.clone(),
    })
}

fn text(document: &Value, key: &str) -> Result<String, String> {
    document
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("the authorization server settings name no `{key}`"))
}

// ---- the browser round trip ---------------------------------------------------------------------

/// The first port to try for a server's callback, derived from its name so that signing in again
/// reuses the registration's `redirect_uri`.
fn port_for(name: &str) -> u16 {
    let mut hash = 0x811c_9dc5u32;
    for byte in name.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    3335 + (hash % 45816) as u16
}

/// Bind a loopback listener on the server's usual port, or the next free one. A changed port means
/// a changed redirect URI, which `authorize` deals with by registering again.
fn bind(start: u16) -> Result<(TcpListener, u16), String> {
    let mut last = format!("127.0.0.1:{start}");
    for offset in 0..20u32 {
        let port = 3335 + ((u32::from(start) - 3335 + offset) % 45816) as u16;
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => return Ok((listener, port)),
            Err(e) => last = format!("127.0.0.1:{port}: {e}"),
        }
    }
    Err(format!("cannot bind the sign-in callback: {last}"))
}

/// Wait for the browser to come back with a code, and answer it with a page a person can read.
///
/// Each connection is read on a thread of its own, because a browser may open a connection before it
/// knows what to send on it, and the real request can arrive on another one meanwhile. A request that
/// is not this sign-in's callback is answered and forgotten: only a callback that carries this
/// sign-in's `state` ends the wait, with its code or with the error the authorization server gave.
fn wait_for_code(
    listener: &TcpListener,
    expected: &str,
    stop: &dyn Fn() -> bool,
) -> Result<String, String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("the sign-in listener: {e}"))?;
    let deadline = Instant::now() + SIGN_IN;
    let (tx, rx) = std::sync::mpsc::channel();
    loop {
        if stop() {
            return Err("the sign-in was cancelled".to_owned());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the browser did not come back within {} minutes",
                SIGN_IN.as_secs() / 60
            ));
        }
        if let Ok(answer) = rx.try_recv() {
            return answer;
        }
        match listener.accept() {
            Ok((sock, _)) => {
                let tx = tx.clone();
                let expected = expected.to_owned();
                std::thread::spawn(move || {
                    if let Some(answer) = callback(sock, &expected) {
                        let _ = tx.send(answer);
                    }
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("the sign-in listener: {e}")),
        }
    }
}

/// Read one request on the callback port. `None` when it is not this sign-in's callback.
fn callback(mut sock: TcpStream, expected: &str) -> Option<Result<String, String>> {
    // The accepted socket must block for the read below. Linux does not pass the listener's
    // non-blocking flag on, but this says so instead of relying on it.
    sock.set_nonblocking(false).ok()?;
    sock.set_read_timeout(Some(Duration::from_secs(30))).ok()?;
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    while !got.windows(4).any(|w| w == b"\r\n\r\n") && got.len() < 16384 {
        match sock.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
        }
    }
    let head = String::from_utf8_lossy(&got);
    let target = head.lines().next()?.split_whitespace().nth(1)?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let params = form_values(query);
    let find = |key: &str| {
        params
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
    };
    if path != "/callback" || find("state").as_deref() != Some(expected) {
        respond(&mut sock, 404, "Not found");
        return None;
    }
    if let Some(error) = find("error") {
        let detail = find("error_description").unwrap_or_default();
        respond(&mut sock, 400, &format!("Sign-in failed: {error}"));
        return Some(Err(format!(
            "the authorization server refused: {error} {detail}"
        )));
    }
    let Some(code) = find("code") else {
        respond(&mut sock, 400, "Sign-in failed: no code arrived.");
        return Some(Err("the callback carried no code".to_owned()));
    };
    respond(&mut sock, 200, "Signed in. You can close this window.");
    Some(Ok(code))
}

fn respond(sock: &mut TcpStream, status: u16, message: &str) {
    let page = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>mcp-remote</title></head>\
         <body><p>{}</p></body></html>",
        escape(message)
    );
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        _ => "Not Found",
    };
    let reply = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
    let _ = sock.write_all(reply.as_bytes());
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Open the URL in the person's browser. A machine with no `xdg-open` opens nothing, and the URL is
/// in the journal and in the tool's answer.
fn open(url: &str) {
    let _ = std::process::Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

// ---- token and registration storage ------------------------------------------------------------

fn cached(name: &str) -> Result<Option<Token>, String> {
    let mut cache = mcp::lock(&TOKENS, "the OAuth tokens");
    let map = cache.get_or_insert_with(HashMap::new);
    if let Some(found) = map.get(name) {
        return Ok(found.clone());
    }
    let found = match secret::lookup(config::SERVICE, &config::account(name, "oauth"))? {
        None => None,
        Some(text) => Some(from_token(&text)?),
    };
    map.insert(name.to_owned(), found.clone());
    Ok(found)
}

fn save_token(name: &str, token: &Token) -> Result<(), String> {
    secret::save(
        config::SERVICE,
        &config::account(name, "oauth"),
        &format!("OAuth token for the MCP server `{name}`"),
        &as_token(token).to_string(),
    )?;
    if let Some(cache) = &mut *mcp::lock(&TOKENS, "the OAuth tokens") {
        cache.insert(name.to_owned(), Some(token.clone()));
    }
    Ok(())
}

fn from_token(text: &str) -> Result<Token, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("a stored OAuth token is not JSON: {e}"))?;
    Ok(Token {
        access: value
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or("a stored OAuth token has no access token")?
            .to_owned(),
        refresh: value
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_owned),
        expires_at: value.get("expires_at").and_then(Value::as_i64),
        scope: value
            .get("scope")
            .and_then(Value::as_str)
            .map(str::to_owned),
        token_type: value
            .get("token_type")
            .and_then(Value::as_str)
            .unwrap_or("Bearer")
            .to_owned(),
    })
}

fn as_token(token: &Token) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("access_token".to_owned(), json!(&token.access));
    if let Some(refresh) = &token.refresh {
        map.insert("refresh_token".to_owned(), json!(refresh));
    }
    if let Some(expires_at) = token.expires_at {
        map.insert("expires_at".to_owned(), json!(expires_at));
    }
    if let Some(scope) = &token.scope {
        map.insert("scope".to_owned(), json!(scope));
    }
    map.insert("token_type".to_owned(), json!(&token.token_type));
    Value::Object(map)
}

fn load_client(name: &str) -> Result<Option<ClientInfo>, String> {
    let Some(text) = secret::lookup(config::SERVICE, &config::account(name, "client"))? else {
        return Ok(None);
    };
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| format!("a stored client registration is not JSON: {e}"))?;
    let text_of = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    Ok(Some(ClientInfo {
        client_id: text_of("client_id").ok_or("a stored registration has no client id")?,
        client_secret: text_of("client_secret"),
        redirect_uri: text_of("redirect_uri").ok_or("a stored registration has no redirect URI")?,
        token_endpoint: text_of("token_endpoint")
            .ok_or("a stored registration has no token endpoint")?,
        authorization_endpoint: text_of("authorization_endpoint")
            .ok_or("a stored registration has no authorization endpoint")?,
        registration_endpoint: text_of("registration_endpoint"),
        resource: text_of("resource"),
        scope: text_of("scope"),
    }))
}

fn save_client(name: &str, info: &ClientInfo) -> Result<(), String> {
    let mut map = serde_json::Map::new();
    for (key, value) in [
        ("client_id", Some(&info.client_id)),
        ("client_secret", info.client_secret.as_ref()),
        ("redirect_uri", Some(&info.redirect_uri)),
        ("token_endpoint", Some(&info.token_endpoint)),
        ("authorization_endpoint", Some(&info.authorization_endpoint)),
        ("registration_endpoint", info.registration_endpoint.as_ref()),
        ("resource", info.resource.as_ref()),
        ("scope", info.scope.as_ref()),
    ] {
        if let Some(value) = value {
            map.insert(key.to_owned(), json!(value));
        }
    }
    secret::save(
        config::SERVICE,
        &config::account(name, "client"),
        &format!("OAuth client registration for the MCP server `{name}`"),
        &Value::Object(map).to_string(),
    )
}

// ---- small pieces -------------------------------------------------------------------------------

fn post_form(endpoint: &str, form: &[(String, String)]) -> Result<http::Response, String> {
    let url = Url::parse(endpoint)?;
    let body = form
        .iter()
        .map(|(name, value)| format!("{}={}", http::encode(name), http::encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let mut client = Client::bare(&url).patient(Duration::from_secs(30));
    client
        .request(
            "POST",
            &url,
            &[
                ("Content-Type", "application/x-www-form-urlencoded"),
                ("Accept", "application/json"),
            ],
            Some(&body),
        )
        .map_err(String::from)
}

fn parse_token(response: &http::Response) -> Result<Token, String> {
    let value: Value = serde_json::from_slice(&response.body)
        .map_err(|e| format!("the token answer is not JSON: {e}"))?;
    let access = value
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or("the token answer names no access token")?;
    Ok(Token {
        access: access.to_owned(),
        refresh: value
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_owned),
        expires_at: value
            .get("expires_in")
            .and_then(Value::as_i64)
            .map(|seconds| now() + seconds),
        scope: value
            .get("scope")
            .and_then(Value::as_str)
            .map(str::to_owned),
        token_type: value
            .get("token_type")
            .and_then(Value::as_str)
            .unwrap_or("Bearer")
            .to_owned(),
    })
}

fn join_query(endpoint: &str, query: &[(String, String)]) -> String {
    let encoded = query
        .iter()
        .map(|(name, value)| format!("{}={}", http::encode(name), http::encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let separator = if endpoint.contains('?') { '&' } else { '?' };
    format!("{endpoint}{separator}{encoded}")
}

/// The `name=value` pairs of a query string, decoded.
fn form_values(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((name, value)) => (decode(name), decode(value)),
            None => (decode(pair), String::new()),
        })
        .collect()
}

/// Percent-decode one query value. A `+` is a space, which is what a form encoder writes.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok());
                match hex {
                    Some(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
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
    String::from_utf8_lossy(&out).into_owned()
}

fn random(bytes: usize) -> Result<Vec<u8>, String> {
    let mut buffer = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut buffer))
        .map_err(|e| format!("cannot read /dev/urandom: {e}"))?;
    Ok(buffer)
}

/// The 32 raw bytes of a SHA-256 digest, for the PKCE challenge.
fn sha256(text: &str) -> Result<Vec<u8>, String> {
    let hex = hash::sha256(text.as_bytes(), || false)?;
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).map_err(|e| format!("a digest: {e}")))
        .collect()
}

fn fresh(token: &Token) -> bool {
    token.expires_at.is_none_or(|at| at > now() + 60)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs() as i64)
        .unwrap_or(0)
}

fn snippet(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    match line.chars().count() > 300 {
        true => format!("{}...", line.chars().take(300).collect::<String>()),
        false => line.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The PKCE vector from RFC 7636 appendix B. A challenge that is wrong by one byte is a sign-in
    /// that fails at the token endpoint with no useful message, so the one known answer is worth a test.
    #[test]
    fn the_pkce_challenge_is_the_one_the_rfc_shows() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            b64::encode_url(&sha256(verifier).expect("a digest")),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn the_callback_port_is_stable_and_inside_the_range_it_says() {
        let port = port_for("example");
        assert_eq!(port, port_for("example"));
        assert!((3335..=49150).contains(&port), "{port}");
        assert_ne!(port_for("one"), port_for("two"));
    }

    #[test]
    fn a_resource_metadata_reference_is_read_from_the_challenge() {
        let header = r#"Bearer realm="mcp", resource_metadata="https://example.org/.well-known/oauth-protected-resource/mcp""#;
        assert_eq!(
            resource_metadata_url(header).as_deref(),
            Some("https://example.org/.well-known/oauth-protected-resource/mcp")
        );
        assert_eq!(resource_metadata_url("Bearer realm=\"mcp\""), None);
    }

    #[test]
    fn a_query_value_is_decoded_before_it_is_used() {
        assert_eq!(decode("a%2Fb+c%3D"), "a/b c=");
        assert_eq!(decode("100%"), "100%");
    }

    #[test]
    fn a_callback_query_yields_its_code_and_state() {
        let pairs = form_values("code=abc%2F1&state=xyz");
        assert_eq!(pairs[0], ("code".to_owned(), "abc/1".to_owned()));
        assert_eq!(pairs[1], ("state".to_owned(), "xyz".to_owned()));
    }

    /// What is written to the keyring must read back as the same token, including the fields that
    /// decide when it is renewed.
    #[test]
    fn a_token_round_trips_through_the_stored_form() {
        let token = Token {
            access: "at".to_owned(),
            refresh: Some("rt".to_owned()),
            expires_at: Some(1_800_000_000),
            scope: Some("read write".to_owned()),
            token_type: "Bearer".to_owned(),
        };
        assert_eq!(
            from_token(&as_token(&token).to_string()).expect("the stored form"),
            token
        );
    }

    #[test]
    fn a_page_that_echoes_a_server_error_cannot_carry_markup() {
        assert_eq!(
            escape("<script>\"x\" & 'y'</script>"),
            "&lt;script&gt;&quot;x&quot; &amp; &#39;y&#39;&lt;/script&gt;"
        );
    }
}
