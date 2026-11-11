//! What the admin door does: list the servers, add and change them, test one, sign in and out.
//!
//! Nothing here serves a remote server. That is the pipe door's work, one per server, and it forwards
//! whole messages without reading them. These tools only change what those doors point at, so a call
//! here costs the network only where testing or signing in genuinely needs it.
//!
//! The split by side effect is the rule from AGENTS.md: reads first, then the two that change a
//! setting, then the two that remove something. `test_server` reaches another machine but changes
//! nothing; it sits with the reads.

use std::time::Duration;

use mcp::{Ctx, Out, Value, json};
use net::http::Client;

use crate::config;
use crate::oauth;

/// How long a connection test waits for the far server to begin answering.
const TEST: Duration = Duration::from_secs(15);

/// Every server this daemon is set up with, and what each one still needs.
///
/// The token is never read. What a card and a caller may learn is whether one is there, or why the
/// keyring could not answer, which are two different states and must not look alike.
pub fn list_servers(_: &Ctx) -> Result<Out, String> {
    let setup = config::setup()?;
    let mut servers = Vec::with_capacity(setup.servers.len());
    for server in &setup.servers {
        let (signed_in, keyring) = match oauth::present(&server.name) {
            Ok(signed_in) => (Some(signed_in), None),
            Err(e) => (None, Some(e)),
        };
        let mut entry = json!({
            "name": server.name,
            "url": server.url,
            "transport": server.transport.name(),
            "headers": server.headers,
            "door": format!("mcp-remote-{}.sock", server.name),
        });
        if let Some(signed_in) = signed_in {
            entry["signed_in"] = json!(signed_in);
        }
        if let Some(why) = keyring {
            entry["keyring"] = json!(why);
        }
        servers.push(entry);
    }
    Ok(json!({ "servers": servers }).into())
}

/// What one server says to a request with no body.
///
/// A remote MCP server is asked one question that costs it nothing: whether it takes a GET at its
/// address. The answer says whether the address is reachable and whether a token is needed, which is
/// what a person setting one up wants to know. The body is never read, so a server that holds an event
/// stream open is not kept waiting.
pub fn test_server(ctx: &Ctx) -> Result<Out, String> {
    let server = find(ctx.str("name")?)?;
    let url = server.parsed()?;
    let token = oauth::access(&server.name)?;
    let mut headers = config::headers_for(&server.name)?;
    if let Some(token) = token {
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
        headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
    }
    headers.push(("Accept".to_owned(), "text/event-stream".to_owned()));

    let answer = Client::bare(&url)
        .patient(TEST)
        .stream("GET", &url, &borrowed(&headers), None);
    let stream = match answer {
        Ok(stream) => stream,
        Err(e) => {
            return Ok(json!({
                "server": server.name,
                "reachable": false,
                "error": e.to_string(),
            })
            .into());
        }
    };
    let status = stream.status();
    let kind = stream
        .header("content-type")
        .unwrap_or("no content type")
        .to_owned();
    // Dropping the stream closes the connection, which is the point of asking only for the head.
    drop(stream);

    let detail = match status {
        200..=299 => format!("it answers a GET with `{kind}`"),
        401 | 403 => "it refuses the request without a sign-in; the first message signs in, or run `authorize` now".to_owned(),
        405 => "it takes no GET, which is what a Streamable HTTP server says; that is normal".to_owned(),
        404 => "nothing is served at that address; check the URL".to_owned(),
        _ => format!("it answered {status} with `{kind}`"),
    };
    Ok(json!({
        "server": server.name,
        "reachable": true,
        "status": status,
        "detail": detail,
    })
    .into())
}

/// Add one server, and the header set to reach it with.
pub fn add_server(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("name")?;
    let url = ctx.str("url")?;
    let transport = ctx.opt_str("transport").unwrap_or("auto");
    let headers = ctx.args.get("headers").filter(|value| !value.is_null());
    config::add(name, url, transport, headers)?;
    mcp::changed(mcp::STATUS);
    Ok(format!(
        "`{name}` is added. Its door does not exist until `cargo xtask install remote` writes the \
         socket unit, so run that once, then register an agent against \
         `mcp-remote-{name}.sock`. If the server asks for a sign-in, the first message opens the \
         browser, or `authorize` signs in ahead of time."
    )
    .into())
}

/// Replace one server's header set.
pub fn set_headers(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("name")?;
    let headers = ctx.args.get("headers");
    config::set_headers(name, headers)?;
    mcp::changed(mcp::STATUS);
    match headers.filter(|value| !value.is_null()) {
        Some(_) => Ok(format!("the headers for `{name}` are replaced").into()),
        None => Ok(format!("the headers for `{name}` are cleared").into()),
    }
}

/// Run the whole OAuth sign-in for one server.
pub fn authorize(ctx: &Ctx) -> Result<Out, String> {
    let server = find(ctx.str("name")?)?;
    let stop = || ctx.cancelled();
    let done = oauth::authorize(&server, &stop)?;
    mcp::changed(mcp::STATUS);
    Ok(done.into())
}

/// Forget the token for one server, and keep the registration.
pub fn sign_out(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("name")?.to_owned();
    find(&name)?;
    oauth::clear_token(&name)?;
    mcp::changed(mcp::STATUS);
    Ok(format!(
        "the token for `{name}` is gone. The next message that needs one says to sign in again."
    )
    .into())
}

/// Remove a server, its secrets, and its door after the next install.
pub fn remove_server(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("name")?;
    config::remove(name)?;
    mcp::changed(mcp::STATUS);
    Ok(format!(
        "`{name}` is removed, and its secrets are cleared. Its socket unit stays until \
         `cargo xtask install remote` runs, which removes it."
    )
    .into())
}

/// One configured server, or an error naming what is missing.
fn find(name: &str) -> Result<config::Server, String> {
    config::setup()?
        .servers
        .into_iter()
        .find(|server| server.name == name)
        .ok_or_else(|| {
            format!(
                "no server named `{name}` is configured. Call `list_servers` for the ones that are."
            )
        })
}

fn borrowed(headers: &[(String, String)]) -> Vec<(&str, &str)> {
    headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect()
}

/// A header set schema, shared by the two tools that take one.
pub fn headers_schema() -> Value {
    json!({
        "type": "object",
        "description": "Header names and values to send with every request to this server. They are \
                        kept in the keyring, because a header often carries a token.",
        "additionalProperties": { "type": "string" },
    })
}
