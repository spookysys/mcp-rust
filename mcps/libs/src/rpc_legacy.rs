//! The envelope for the `initialize` era of MCP, up to and including `2025-11-25`.
//!
//! # Why this file exists, and when to delete it
//!
//! The current protocol is `2026-07-28`. It has no `initialize` handshake: each request names its own
//! version in `_meta`, and `server/discover` reports what the server speaks. `rpc.rs` is that
//! envelope, and the `modern` feature selects it.
//!
//! This file stays because one client we use cannot speak the new protocol. OpenCode 1.18.19, the
//! latest published version, pins `2025-11-25` and has no `server/discover` and no
//! `subscriptions/listen`. The cause is upstream: the new protocol ships in the v2 SDK packages, and
//! OpenCode uses the v1 package. No date exists for that move.
//!
//! Claude Code implements the new protocol, but 2.1.238 sends `initialize` and never probes unless
//! `MCP_PROTOCOL_NEGOTIATION=auto` is set - 2.1.237 probed by default, and the release changed it. So
//! this build is the one either client reaches unaided, and that is why it is the default. Check with
//! `cargo xtask verify` rather than trusting this comment: it asks both clients about both builds, and
//! it exists because this paragraph went out of date in a day.
//!
//! **When OpenCode ships the v2 SDK, make `modern` the default, then delete this file and the
//! feature.** Nothing else depends on it: every feature lives in `feature.rs` and is written once, and
//! no backend names a protocol version.
//!
//! What is left here is only what this protocol does differently: it opens with a handshake instead of
//! a discovery call, it is told once how much to log instead of on each request, it subscribes to a
//! resource by uri instead of by opening a stream, and its results wear no wrapper.

use serde_json::{Value, json};

use crate::feature::{self, Fault, INVALID_PARAMS, METHOD_NOT_FOUND};
use crate::{Door, Mcp, Wire, subs};

/// The versions we speak, newest first. Negotiation answers the client with its own version when that
/// version is here; an unknown one falls back to the first entry.
const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const PROGRESS_TOKEN: &str = "progressToken";

/// Everything the dispatcher knows about one connection.
pub(crate) struct Session {
    /// The door this connection was accepted on, decided in `sock` by the kernel and passed in here -
    /// never from a message. It *is* the tool list: there is no filtering step anywhere below,
    /// because a door already carries exactly what it serves.
    pub door: &'static Door,
    /// Identifies the connection to the registry.
    pub id: u64,
    /// Where a notification for this connection goes.
    pub tx: std::sync::mpsc::Sender<Vec<u8>>,
}

/// Turn one message into at most one response.
///
/// `None` means no response is owed now: a notification is never answered, and a request the caller
/// cancelled may never be spoken of again.
pub(crate) fn answer<T: Mcp>(req: &Value, session: &Session) -> Option<Value> {
    let method = req
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = req.get("params").unwrap_or(&Value::Null);

    // A message with no id is a notification and gets no reply. `notifications/initialized` needs no
    // branch of its own; `notifications/cancelled` does, because it is how a caller says it has
    // stopped waiting.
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
    let wire = Wire {
        tx: session.tx.clone(),
        // A caller opts into progress on each request, exactly as in the newer protocol.
        progress: params
            .get("_meta")
            .and_then(|m| m.get(PROGRESS_TOKEN))
            .cloned(),
        // Logging differs: this protocol is told once, with `logging/setLevel`, and the answer is
        // remembered for the connection. `feature.rs` never learns which of the two it was.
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

        // Told once, and remembered until the connection goes. The newer protocol dropped this in
        // favour of a level on each request, which is why nothing below this file knows it happened.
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

        // Nothing else is registered. `server/discover` and `subscriptions/listen` land here too: they
        // belong to the newer protocol, which this build does not serve.
        other => Err(Fault::new(
            METHOD_NOT_FOUND,
            format!("method not found: {other}"),
        )),
    };

    // The caller gave up while this ran. The protocol forbids another word about it. The flag is the
    // one this request has held since it started, so a half-closed connection - which is still owed
    // its answer - is not mistaken for a cancelled one.
    subs::finish(session.id, &id);
    if stop.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }

    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(f) => error(id, f),
    })
}

/// The handshake: one version for the whole connection, agreed once.
fn initialize<T: Mcp>(door: &Door, params: &Value) -> Value {
    let mut result = json!({
        "protocolVersion": negotiate(params),
        "capabilities": feature::capabilities(door),
        "serverInfo": { "name": T::NAME, "version": T::VERSION },
    });
    // Absent, not null, when a backend stays silent. `instructions` is an optional *string* in the
    // schema, so a null is a type error - and a strict client rejects the whole handshake over it,
    // which is a dead server rather than a missing hint. Writing `"instructions": T::instructions()`
    // inside the literal above emits exactly that null, because `json!` renders `None` rather than
    // dropping the key.
    if let Some(text) = T::instructions() {
        result["instructions"] = json!(text);
    }
    result
}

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

fn with_uri(params: &Value, f: impl FnOnce(&str) -> Value) -> Result<Value, Fault> {
    match params.get("uri").and_then(Value::as_str) {
        Some(uri) => Ok(f(uri)),
        None => Err(Fault::new(INVALID_PARAMS, "`uri` is required".to_owned())),
    }
}

pub(crate) fn fault(id: Value, code: i32, message: &str) -> Value {
    error(id, Fault::new(code, message.to_owned()))
}

fn error(id: Value, f: Fault) -> Value {
    let mut e = json!({ "code": f.code, "message": f.message });
    if let Some(data) = f.data {
        e["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": e })
}
