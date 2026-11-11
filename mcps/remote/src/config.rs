//! Which remote servers this daemon serves, and where their secrets live.
//!
//! The list of servers is the whole of what this daemon offers: each one becomes a door named after
//! it, and a door that is not in this file does not exist. That is why the list is a setting and not
//! a tool argument taken at face value. A URL that arrived in a mail is not reachable until a person
//! has added it here.
//!
//! What each value is follows the one rule in AGENTS.md: a secret is in the keyring and nothing else
//! is. A custom header often carries a token, so the header set is a secret and lives in the keyring.
//! The settings carry only the fact that one was set, which is also what tells a page there is
//! something to look up. The OAuth token and the registered client are secrets for the same reason
//! and live under their own account names in the same service.
//!
//! The settings file is read once and kept. A server added while the daemon runs appears in the file
//! and in the next `cargo xtask install remote`, but its socket is written then too. A running daemon
//! cannot grow a listener that systemd does not know about, and pretending otherwise would leave an
//! agent registered against a socket that does not exist.

use std::sync::Mutex;

use mcp::{Value, json, secret, store, xdg};
use net::http::Url;

/// The keyring service every secret of this backend is filed under.
pub const SERVICE: &str = "mcp-remote";
/// The settings file, under `$XDG_CONFIG_HOME/mcp-remote/`.
const FILE: &str = "servers.json";

/// How a door reaches its server. `Auto` tries Streamable HTTP and falls back to the older SSE pair,
/// which is what `mcp-remote` calls `http-first`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Auto,
    Http,
    Sse,
}

impl Transport {
    pub fn name(self) -> &'static str {
        match self {
            Transport::Auto => "auto",
            Transport::Http => "http",
            Transport::Sse => "sse",
        }
    }

    fn parse(text: &str) -> Result<Transport, String> {
        match text {
            "auto" => Ok(Transport::Auto),
            "http" => Ok(Transport::Http),
            "sse" => Ok(Transport::Sse),
            other => Err(format!(
                "`{other}` is not a transport; use auto, http, or sse"
            )),
        }
    }
}

/// One remote server, and the door it becomes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub name: String,
    /// The URL as the person wrote it. Parsed on each use, so a hand-edited mistake is reported when
    /// it matters rather than shared as a struct that looks agreed.
    pub url: String,
    pub transport: Transport,
    /// Whether a header set is stored in the keyring. The settings never carry the headers themselves.
    pub headers: bool,
}

impl Server {
    pub fn parsed(&self) -> Result<Url, String> {
        Url::parse(&self.url).map_err(|e| format!("`{}`: {e}", self.name))
    }
}

/// What the settings file holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Setup {
    pub servers: Vec<Server>,
}

/// The settings, once read. `None` means they have not been read yet, not that there are none.
static SETUP: Mutex<Option<Setup>> = Mutex::new(None);

/// The settings as they stand.
///
/// A settings file that exists but does not parse is an error, never an empty default. Losing the
/// server list silently and reporting "not set up" would send somebody to add servers they already had.
pub fn setup() -> Result<Setup, String> {
    let mut cached = mcp::lock(&SETUP, "the remote setup");
    if let Some(known) = cached.as_ref() {
        return Ok(known.clone());
    }
    let loaded = match store::load(&xdg::config("remote")?, FILE)? {
        None => Setup::default(),
        Some(saved) => from_saved(&saved)?,
    };
    *cached = Some(loaded.clone());
    Ok(loaded)
}

/// The settings a saved value names. The shape is one thing, written and read in one place, so the
/// file, the status card, and the tool answers cannot drift apart.
fn from_saved(saved: &Value) -> Result<Setup, String> {
    let list = saved
        .get("servers")
        .and_then(Value::as_array)
        .ok_or("the saved setup names no server list")?;
    let mut servers = Vec::with_capacity(list.len());
    for entry in list {
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .ok_or("a saved server has no name")?;
        check_name(name)?;
        let url = entry
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("the server `{name}` has no URL"))?;
        check_url(url).map_err(|e| format!("`{name}`: {e}"))?;
        let transport = entry
            .get("transport")
            .and_then(Value::as_str)
            .unwrap_or("auto");
        servers.push(Server {
            name: name.to_owned(),
            url: url.to_owned(),
            transport: Transport::parse(transport).map_err(|e| format!("`{name}`: {e}"))?,
            headers: entry
                .get("headers")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    Ok(Setup { servers })
}

/// The value the settings file holds for a setup.
fn as_saved(setup: &Setup) -> Value {
    let servers: Vec<Value> = setup
        .servers
        .iter()
        .map(|server| {
            json!({
                "name": &server.name,
                "url": &server.url,
                "transport": server.transport.name(),
                "headers": server.headers,
            })
        })
        .collect();
    json!({ "servers": servers })
}

/// Change the settings, with no other change able to run in between.
fn change<T>(change: impl FnOnce(&mut Setup) -> Result<T, String>) -> Result<T, String> {
    store::update(&xdg::config("remote")?, FILE, |saved| {
        let mut setup = if saved.is_null() {
            Setup::default()
        } else {
            from_saved(saved)?
        };
        let done = change(&mut setup)?;
        *saved = as_saved(&setup);
        *mcp::lock(&SETUP, "the remote setup") = Some(setup);
        Ok(done)
    })
}

/// Add a server and, when one is given, its header set.
pub fn add(name: &str, url: &str, transport: &str, headers: Option<&Value>) -> Result<(), String> {
    check_name(name)?;
    let url = check_url(url)?;
    let transport = Transport::parse(transport)?;
    let headers = headers.map(header_list).transpose()?;

    // A duplicate is refused before the keyring is touched, so a failed add cannot overwrite the
    // headers of the server that is already there.
    if setup()?.servers.iter().any(|server| server.name == name) {
        return Err(format!("a server named `{name}` is already configured"));
    }
    if let Some(headers) = &headers {
        save_headers(name, headers)?;
    }
    let done = change(|setup| {
        if setup.servers.iter().any(|server| server.name == name) {
            return Err(format!("a server named `{name}` is already configured"));
        }
        setup.servers.push(Server {
            name: name.to_owned(),
            url: url.text(),
            transport,
            headers: headers.is_some(),
        });
        Ok(())
    });
    if done.is_err() && headers.is_some() {
        let _ = secret::clear(SERVICE, &account(name, "headers"));
    }
    done
}

/// Remove a server, and the secrets that belonged to it.
pub fn remove(name: &str) -> Result<(), String> {
    change(|setup| {
        let at = setup
            .servers
            .iter()
            .position(|server| server.name == name)
            .ok_or_else(|| format!("no server named `{name}` is configured"))?;
        setup.servers.remove(at);
        Ok(())
    })?;

    // The settings no longer name it, so the door is gone either way. What can fail is the keyring,
    // and a locked one must be said out loud rather than leaving a token behind in silence.
    let mut trouble = Vec::new();
    for kind in ["headers", "oauth", "client"] {
        if let Err(e) = secret::clear(SERVICE, &account(name, kind)) {
            trouble.push(e);
        }
    }
    match trouble.is_empty() {
        true => Ok(()),
        false => Err(format!(
            "`{name}` is removed, but a secret for it could not be cleared: {}",
            trouble.join("; ")
        )),
    }
}

/// Replace a server's header set, or clear it when `headers` is absent or null.
pub fn set_headers(name: &str, headers: Option<&Value>) -> Result<(), String> {
    let headers = match headers {
        None | Some(Value::Null) => None,
        Some(value) => Some(header_list(value)?),
    };
    if !setup()?.servers.iter().any(|server| server.name == name) {
        return Err(format!("no server named `{name}` is configured"));
    }
    match &headers {
        Some(headers) => save_headers(name, headers)?,
        None => secret::clear(SERVICE, &account(name, "headers"))?,
    }
    change(|setup| {
        if let Some(server) = setup.servers.iter_mut().find(|server| server.name == name) {
            server.headers = headers.is_some();
        }
        Ok(())
    })
}

/// The headers to send to one server, sorted by name. A JSON object here keeps no order of its own.
pub fn headers_for(name: &str) -> Result<Vec<(String, String)>, String> {
    // The settings say whether a set exists, so a server with none is answered without asking the
    // keyring. Every message on a pipe door calls this, and a process per message is not free.
    if !setup()?
        .servers
        .iter()
        .any(|server| server.name == name && server.headers)
    {
        return Ok(Vec::new());
    }
    let Some(text) = secret::lookup(SERVICE, &account(name, "headers"))? else {
        return Ok(Vec::new());
    };
    let saved: Value = serde_json::from_str(&text)
        .map_err(|e| format!("the stored headers for `{name}` are not JSON: {e}"))?;
    header_list(&saved)
}

fn save_headers(name: &str, headers: &[(String, String)]) -> Result<(), String> {
    let object: serde_json::Map<String, Value> = headers
        .iter()
        .map(|(name, value)| (name.clone(), Value::String(value.clone())))
        .collect();
    secret::save(
        SERVICE,
        &account(name, "headers"),
        &format!("HTTP headers for the MCP server `{name}`"),
        &Value::Object(object).to_string(),
    )
}

/// The keyring account for one kind of secret belonging to one server.
pub fn account(server: &str, kind: &str) -> String {
    format!("{server}+{kind}")
}

/// A door suffix and a keyring account are both built from a name, so the name must be safe in both.
fn check_name(name: &str) -> Result<(), String> {
    if name == "admin" {
        return Err("`admin` names the door this daemon keeps for its own settings".to_owned());
    }
    if name.is_empty() {
        return Err("a server needs a name".to_owned());
    }
    if name.len() > 32 {
        return Err(format!("`{name}` is longer than 32 characters"));
    }
    if !name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit()) {
        return Err(format!(
            "`{name}` must start with a lowercase letter or a digit"
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err(format!(
            "`{name}` may use only lowercase letters, digits, `-`, and `_`"
        ));
    }
    Ok(())
}

/// A URL this daemon may reach, and the reason when it may not.
///
/// Plain HTTP is allowed only to loopback. Elsewhere it would put the OAuth token on the wire for
/// anyone between here and the server, and `mcp-remote` refuses it for the same reason.
fn check_url(text: &str) -> Result<Url, String> {
    let url = Url::parse(text)?;
    if url.scheme == "http" && !matches!(url.host.as_str(), "127.0.0.1" | "localhost" | "[::1]") {
        return Err(format!(
            "`{}` is not https, so the token would travel in the clear; use https, or a loopback address",
            url.text()
        ));
    }
    Ok(url)
}

/// A header set from a tool argument, checked before it can reach a request line.
fn header_list(value: &Value) -> Result<Vec<(String, String)>, String> {
    let object = value
        .as_object()
        .ok_or("headers must be an object of header names and values")?;
    object
        .iter()
        .map(|(name, value)| {
            check_header_name(name)?;
            let value = value
                .as_str()
                .ok_or_else(|| format!("the header `{name}` must have a text value"))?;
            if value.contains(['\r', '\n']) {
                return Err(format!("the header `{name}` contains a line break"));
            }
            Ok((name.clone(), value.to_owned()))
        })
        .collect()
}

/// The names the HTTP client writes for itself. A second one would make the request malformed, and
/// `content-length` would desynchronise the connection, so they are refused rather than merged.
const OWNED: [&str; 4] = ["host", "content-length", "connection", "transfer-encoding"];

fn check_header_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("a header needs a name".to_owned());
    }
    let token = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    if !token {
        return Err(format!("`{name}` is not a header name"));
    }
    if OWNED.contains(&name.to_ascii_lowercase().as_str()) {
        return Err(format!(
            "`{name}` is written by this daemon and cannot be set here"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_is_safe_in_a_socket_and_a_keyring_is_accepted() {
        for name in ["example", "my-server", "a_b2", "0day"] {
            assert!(check_name(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn a_name_that_would_break_a_path_or_a_keyring_account_is_refused() {
        let long = "x".repeat(33);
        for name in [
            "",
            "Admin",
            "admin",
            "two words",
            "a/b",
            "-lead",
            long.as_str(),
        ] {
            assert!(check_name(name).is_err(), "{name}");
        }
    }

    /// The rule that keeps a token off a plain connection to somebody else's machine.
    #[test]
    fn plain_http_is_allowed_only_to_this_machine() {
        assert!(check_url("http://127.0.0.1:8080/mcp").is_ok());
        assert!(check_url("http://localhost:8080/mcp").is_ok());
        assert!(check_url("https://example.org/mcp").is_ok());
        let refused = check_url("http://example.org/mcp").unwrap_err();
        assert!(refused.contains("not https"), "{refused}");
    }

    #[test]
    fn an_unknown_transport_is_named_in_the_error() {
        assert_eq!(Transport::parse("auto").expect("auto"), Transport::Auto);
        let refused = Transport::parse("websocket").unwrap_err();
        assert!(refused.contains("websocket"), "{refused}");
    }

    /// A header with a line break would end the header block and let its author write the next line.
    #[test]
    fn a_header_value_with_a_line_break_is_refused() {
        let value = json!({ "X-Trace": "one\r\nX-Other: two" });
        let refused = header_list(&value).unwrap_err();
        assert!(refused.contains("line break"), "{refused}");
    }

    #[test]
    fn a_header_the_client_writes_itself_is_refused() {
        let value = json!({ "Content-Length": "99" });
        let refused = header_list(&value).unwrap_err();
        assert!(refused.contains("written by this daemon"), "{refused}");
    }
}
