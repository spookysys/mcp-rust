//! The envelope for the `initialize` era of MCP, up to and including `2025-11-25`.
//!
//! This is the default build. It is compiled when the `modern` feature is off, and it is the build
//! either client this project uses can reach without being told anything.
//!
//! # Why this file still exists
//!
//! The current protocol is `2026-07-28`, and `rpc.rs` is its envelope. This older one stays because one
//! client cannot yet speak the new protocol. OpenCode 1.18.19, the latest release, pins `2025-11-25`:
//! the new protocol ships in the v2 SDK packages, and OpenCode uses v1. Claude Code implements the new
//! protocol, but 2.1.238 sends `initialize` and never probes unless `MCP_PROTOCOL_NEGOTIATION=auto` is
//! set. So this build is the one either client reaches unaided, which is why it is the default.
//!
//! # When to delete it
//!
//! When OpenCode ships the v2 SDK, make `modern` the default, then delete this file and the feature.
//! Nothing else depends on it: every method body is in `feature.rs`, written once, and no backend names
//! a protocol version. Check the client situation with `cargo xtask verify` rather than trusting this
//! comment, which went out of date once already.
//!
//! What this file holds is only what the older protocol does differently: it opens with a handshake
//! instead of a discovery call, it is told the log level once instead of on each request, it subscribes
//! to a resource by URI instead of opening a stream, and its results wear no wrapper.

use serde_json::{Value, json};

use crate::feature::{self, Fault, INVALID_PARAMS, METHOD_NOT_FOUND};
use crate::{Door, Mcp, Wire, subs};

/// The versions this build speaks, newest first. Negotiation answers a client with its own version when
/// it is one of these, and falls back to the newest otherwise.
const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const PROGRESS_TOKEN: &str = "progressToken";

/// What the dispatcher knows about one connection: the door it arrived on, its registry id, and the
/// channel its writer thread drains.
pub(crate) struct Session {
    pub door: &'static Door,
    pub id: u64,
    pub tx: std::sync::mpsc::Sender<Vec<u8>>,
}

/// Turn one message into at most one response. `None` means none is owed: a notification, or a request
/// the caller cancelled while it ran.
pub(crate) fn answer<T: Mcp>(req: &Value, session: &Session) -> Option<Value> {
    let method = req
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = req.get("params").unwrap_or(&Value::Null);

    // A message with no id is a notification and gets no reply. `notifications/initialized` needs no
    // handling; `notifications/cancelled` does, because it is how a caller says it has stopped waiting.
    let Some(id) = req.get("id").cloned() else {
        if method == "notifications/cancelled"
            && let Some(cancelled) = params.get("requestId")
        {
            subs::cancel(session.id, cancelled);
        }
        return None;
    };

    let door = session.door;
    let cancelled = subs::begin(session.id, &id);
    let stop = std::sync::Arc::clone(&cancelled);
    // Progress is read per request, as in the newer protocol. Logging is not: this protocol set the
    // level once with `logging/setLevel`, and it is remembered per connection, so it is read from the
    // registry here. `feature.rs` never learns which of the two protocols set it.
    let wire = Wire {
        tx: session.tx.clone(),
        progress: params
            .get("_meta")
            .and_then(|m| m.get(PROGRESS_TOKEN))
            .cloned(),
        logging: subs::level(session.id),
        cancelled,
    };

    let result = match method {
        "initialize" => Ok(initialize::<T>(door, params)),
        "ping" => Ok(json!({})),

        "tools/list" => feature::tools_list(door, params),
        "tools/call" => feature::tools_call(door, params, &wire),

        "resources/list" => feature::resources_list(door, params),
        "resources/templates/list" => feature::templates_list(door, params),
        "resources/read" => feature::resources_read::<T>(door, params, &wire),
        "resources/subscribe" => with_uri(params, |uri| {
            subs::subscribe(session.id, uri);
            json!({})
        }),
        "resources/unsubscribe" => with_uri(params, |uri| {
            subs::unsubscribe(session.id, uri);
            json!({})
        }),

        "prompts/list" => feature::prompts_list(door, params),
        "prompts/get" => feature::prompts_get(door, params, &wire),

        "completion/complete" => feature::complete(door, params, &wire),

        // Set once and remembered for the connection. The newer protocol dropped this for a level on
        // each request, which is why nothing below this file knows the difference.
        "logging/setLevel" => {
            let level = feature::wanted_level(params.get("level").and_then(Value::as_str));
            match level {
                Ok(Some(level)) => {
                    subs::set_level(session.id, level);
                    Ok(json!({}))
                }
                Ok(None) => Err(Fault::new(
                    INVALID_PARAMS,
                    "`level` is required and must be a log level".to_owned(),
                )),
                Err(f) => Err(f),
            }
        }

        // Anything else is unknown here. `server/discover` and `subscriptions/listen` land here too:
        // they belong to the newer protocol, which this build does not serve.
        other => Err(Fault::new(
            METHOD_NOT_FOUND,
            format!("method not found: {other}"),
        )),
    };

    subs::finish(session.id, &id);
    // If the caller cancelled while this ran, say nothing more. The flag is this request's own, so a
    // half-closed connection, still owed its answer, is not mistaken for a cancelled one.
    if stop.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }

    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(f) => error(id, f),
    })
}

/// The handshake: agree one protocol version for the whole connection, and report capabilities and
/// identity. `instructions` is omitted when the backend has none, never sent as null.
fn initialize<T: Mcp>(door: &Door, params: &Value) -> Value {
    let mut result = json!({
        "protocolVersion": negotiate(params),
        "capabilities": feature::capabilities(door),
        "serverInfo": { "name": T::NAME, "version": T::VERSION },
    });
    if let Some(text) = T::instructions() {
        result["instructions"] = json!(text);
    }
    result
}

/// Pick the version to answer the handshake with: the client's own if this build speaks it, otherwise
/// the newest this build speaks.
fn negotiate(params: &Value) -> &'static str {
    let asked = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or_default();
    PROTOCOLS
        .iter()
        .find(|v| **v == asked)
        .copied()
        .unwrap_or(PROTOCOLS[0])
}

/// Read the `uri` a subscribe or unsubscribe names, or fault when it is missing.
fn with_uri(params: &Value, f: impl FnOnce(&str) -> Value) -> Result<Value, Fault> {
    match params.get("uri").and_then(Value::as_str) {
        Some(uri) => Ok(f(uri)),
        None => Err(Fault::new(INVALID_PARAMS, "`uri` is required".to_owned())),
    }
}

/// Build a JSON-RPC error for a bare code and message. `sock.rs` calls this for the failures it meets
/// before a `Fault` exists - a parse error, or a connection over its in-flight limit.
pub(crate) fn fault(id: Value, code: i32, message: &str) -> Value {
    error(id, Fault::new(code, message.to_owned()))
}

fn error(id: Value, f: Fault) -> Value {
    let mut e = json!({ "code": f.code, "message": f.message });
    // Absent, not null: `data` is optional, and a strict client rejects a message that sends it as null.
    if let Some(data) = f.data {
        e["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": e })
}
