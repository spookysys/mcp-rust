//! The envelope for MCP `2026-07-28`, and nothing else.
//!
//! There is no handshake. Every request declares its protocol version and its capabilities in `_meta`,
//! and the daemon accepts or refuses each request on its own. `server/discover` reports what the
//! daemon speaks, and `subscriptions/listen` opens a stream of notifications that lasts until the
//! client ends it.
//!
//! What each method *answers* lives in `feature.rs`, shared with the other protocol. This file holds
//! only what is peculiar to this one: the metadata every request must carry, the wrapper every result
//! wears, and how a subscription opens. Nothing here asks which protocol a request is using, because
//! the build already decided.

use serde_json::{Value, json};

use crate::feature::{self, Fault, INVALID_PARAMS, METHOD_NOT_FOUND};
use crate::{Door, Mcp, Wire, subs};

/// The one version this build serves. A client names its version on every request, so there is no list
/// to negotiate against and no session to remember a choice in.
pub(crate) const PROTOCOL: &str = "2026-07-28";

/// Reserved `_meta` keys. Any prefix whose second label is `modelcontextprotocol` belongs to the
/// specification, so these names are fixed and ours may never look like them.
const PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const LOG_LEVEL: &str = "io.modelcontextprotocol/logLevel";
const PROGRESS_TOKEN: &str = "progressToken";

/// `UnsupportedProtocolVersionError`. The specification reserves -32020 to -32099 and defines this one,
/// so it may only be sent with that meaning.
const UNSUPPORTED_VERSION: i32 = -32022;

/// Who may keep a copy of a result. Always `private` here: every socket lives in one person's runtime
/// directory and serves that person, so nothing a daemon says may be shared with another caller. It is
/// also what stops a proxy handing one door's tool list to a connection on a different door.
const CACHE_SCOPE: &str = "private";
/// How long a list stays fresh. A door's tools, resources, templates and prompts are `const` slices and
/// the version this build serves is fixed, so nothing in them can change while the process lives.
const LIST_TTL: u64 = 300_000;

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
/// `None` means no response is owed now. That covers a notification, which is never answered; an open
/// `subscriptions/listen`, whose reply is the stream that follows it; and a request the caller
/// cancelled, about which nothing more may be said.
pub(crate) fn answer<T: Mcp>(req: &Value, session: &Session) -> Option<Value> {
    let method = req
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = req.get("params").unwrap_or(&Value::Null);

    // A message with no id is a notification and gets no reply. It is read before the id because one
    // of them ends a subscription or a running call, and that is the client's only way to say it has
    // stopped waiting.
    let Some(id) = req.get("id").cloned() else {
        if method == "notifications/cancelled"
            && let Some(cancelled) = params.get("requestId")
        {
            subs::cancel(session.id, cancelled);
        }
        return None;
    };

    // The handshake of the older protocol arrives with no `_meta` at all, so it has to be answered
    // before the check below or the client is told only that a field is missing. A client of that era
    // cannot move forward on its own, and this message may be the only thing it can show a person, so
    // it names the version this build does serve and the method that replaced the handshake.
    if method == "initialize" {
        return Some(error(
            id,
            Fault::new(
                METHOD_NOT_FOUND,
                format!(
                    "this server speaks MCP {PROTOCOL}, which has no `initialize` handshake; \
                     call `server/discover` instead"
                ),
            ),
        ));
    }

    let wire = match declared(params, session) {
        Ok(wire) => wire,
        Err(f) => return Some(error(id, f)),
    };

    // A subscription is registered and acknowledged, and the request stays open. Returning here is
    // what keeps it off the in-flight count: the registry entry outlives this thread, so nothing is
    // parked and no slot is held for as long as a page is watching.
    if method == "subscriptions/listen" {
        subs::listen(session.id, &id, watched(params));
        return None;
    }

    let cancelled = subs::begin(session.id, &id);
    let stop = std::sync::Arc::clone(&cancelled);
    let wire = Wire { cancelled, ..wire };
    let door = session.door;

    let result = match method {
        "server/discover" => Ok(discover::<T>(door)),
        "ping" => Ok(json!({})),

        "tools/list" => feature::tools_list(door, params),
        "tools/call" => feature::tools_call(door, params, &wire),

        "resources/list" => feature::resources_list(door, params),
        "resources/templates/list" => feature::templates_list(door, params),
        "resources/read" => feature::resources_read::<T>(door, params, &wire),

        "prompts/list" => feature::prompts_list(door, params),
        "prompts/get" => feature::prompts_get(door, params, &wire),

        "completion/complete" => feature::complete(door, params, &wire),

        // Nothing else is registered. `logging/setLevel` lands here too: this protocol carries the
        // level on each request instead, so there is nothing to set.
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
        Ok(mut result) => {
            // These belong on every result, so they are added at the one place that wraps one. A
            // method cannot forget what it never writes.
            if let Some(obj) = result.as_object_mut() {
                obj.insert("resultType".into(), json!("complete"));
                obj.insert(
                    "_meta".into(),
                    json!({ SERVER_INFO: { "name": T::NAME, "version": T::VERSION } }),
                );
                if let Some(ttl) = ttl(method) {
                    obj.insert("ttlMs".into(), json!(ttl));
                    obj.insert("cacheScope".into(), json!(CACHE_SCOPE));
                }
            }
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
        }
        Err(f) => error(id, f),
    })
}

/// What every request must declare, because no handshake precedes it, and what it may ask for while it
/// runs.
///
/// The daemon reads neither the client's name nor its capabilities: it never asks the client for
/// anything, so it needs neither. They are still required here, because a field the specification
/// makes mandatory is one a client must be told about while the mistake is cheap.
fn declared(params: &Value, session: &Session) -> Result<Wire, Fault> {
    let meta = params.get("_meta").unwrap_or(&Value::Null);

    let Some(asked) = meta.get(PROTOCOL_VERSION).and_then(Value::as_str) else {
        return Err(Fault::new(
            INVALID_PARAMS,
            format!("`params._meta.{PROTOCOL_VERSION}` is required on every request"),
        ));
    };
    if asked != PROTOCOL {
        return Err(Fault::new(
            UNSUPPORTED_VERSION,
            "Unsupported protocol version".to_owned(),
        )
        .with(json!({ "supported": [PROTOCOL], "requested": asked })));
    }
    if meta.get(CLIENT_CAPABILITIES).is_none() {
        return Err(Fault::new(
            INVALID_PARAMS,
            format!("`params._meta.{CLIENT_CAPABILITIES}` is required on every request"),
        ));
    }

    Ok(Wire {
        tx: session.tx.clone(),
        // Both are per-request here: a caller says on each request whether it wants to be told how far
        // along the work is, and how much it wants to hear about.
        progress: meta.get(PROGRESS_TOKEN).cloned(),
        logging: feature::wanted_level(meta.get(LOG_LEVEL).and_then(Value::as_str))?,
        cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    })
}

/// The versions, capabilities and identity of this daemon, in one request.
///
/// `supportedVersions` names one version, because a client copies that value into the `_meta` of every
/// later request, and a version this build does not serve would be useless there.
fn discover<T: Mcp>(door: &Door) -> Value {
    let mut result = json!({
        "supportedVersions": [PROTOCOL],
        "capabilities": feature::capabilities(door),
    });
    // Absent, not null, when a backend stays silent. `instructions` is an optional *string* in the
    // schema, so a null is a type error - and a strict client rejects the whole result over it, which
    // is a dead server rather than a missing hint. Writing `"instructions": T::instructions()` inside
    // the literal above emits exactly that null, because `json!` renders `None` rather than dropping
    // the key.
    if let Some(text) = T::instructions() {
        result["instructions"] = json!(text);
    }
    result
}

/// The resource uris a `subscriptions/listen` asked to watch.
///
/// Only `resourceSubscriptions` is read. The other filters name lists that cannot change here, and a
/// server may not send a notification type the client did not ask for.
fn watched(params: &Value) -> Vec<String> {
    params
        .get("notifications")
        .and_then(|n| n.get("resourceSubscriptions"))
        .and_then(Value::as_array)
        .map(|uris| {
            uris.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// How long a client may treat a result as fresh, for the methods the specification makes cacheable.
/// `None` means the method is not one of them and its result carries no hint.
///
/// A strict client refuses a cacheable result that arrives without these, so this is not advice: the
/// specification says a server must send them.
fn ttl(method: &str) -> Option<u64> {
    match method {
        "server/discover"
        | "tools/list"
        | "resources/list"
        | "resources/templates/list"
        | "prompts/list" => Some(LIST_TTL),
        // A resource is the thing that does change, and the daemon pushes the moment it does. A client
        // holding a copy would be showing something already corrected, so nothing here stays fresh.
        "resources/read" => Some(0),
        _ => None,
    }
}

pub(crate) fn fault(id: Value, code: i32, message: &str) -> Value {
    error(id, Fault::new(code, message.to_owned()))
}

fn error(id: Value, f: Fault) -> Value {
    let mut e = json!({ "code": f.code, "message": f.message });
    // Absent, not null: `data` is optional, and the same rule that governs `instructions` governs it.
    if let Some(data) = f.data {
        e["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": e })
}
