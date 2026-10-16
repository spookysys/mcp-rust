//! The envelope for MCP `2026-07-28`, the `--modern` build.
//!
//! This protocol has no handshake. Every request declares its version and capabilities in `_meta`,
//! `server/discover` reports what the daemon speaks, and `subscriptions/listen` opens a notification
//! stream that lasts until the client ends it. The method bodies live in `feature.rs`; this file adds
//! only what is peculiar to this protocol - the metadata each request must carry, the wrapper each
//! result wears, and how a subscription opens. Nothing here asks which protocol a request uses, because
//! the build has already settled that.

use serde_json::{Value, json};

use crate::feature::{self, Fault, INVALID_PARAMS, METHOD_NOT_FOUND, PROGRESS_TOKEN, error};
use crate::sock::Session;
use crate::{Door, Mcp, Wire, subs};

/// The one version this build serves. A client repeats it in the `_meta` of every request, so there is
/// no list to negotiate and no session to remember a choice in.
pub(crate) const PROTOCOL: &str = "2026-07-28";

// The `_meta` keys the protocol reserves. Anything under `io.modelcontextprotocol/` belongs to the
// specification, so these names are fixed and ours never look like them.
const PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const LOG_LEVEL: &str = "io.modelcontextprotocol/logLevel";

/// The protocol's error code for a version it does not serve. The specification reserves this number
/// for exactly this case.
const UNSUPPORTED_VERSION: i32 = -32022;

/// Who may keep a cached result. Always `private`: every socket serves one person in their own runtime
/// directory, so nothing the daemon says may be shared with another caller.
const CACHE_SCOPE: &str = "private";
/// How long a list stays fresh, in milliseconds. Five minutes is safe because a list that can move says
/// so: a door whose list is asked for advertises `listChanged` and sends it, which is what tells a
/// client to drop what it cached. The value only has to be non-zero for a client to cache at all.
const LIST_TTL: u64 = 300_000;

/// Turn one message into at most one response.
///
/// `None` means no response is owed now: a notification, an open `subscriptions/listen` whose reply is
/// the stream that follows it, or a request the caller cancelled while it ran.
pub(crate) fn answer<T: Mcp>(req: &Value, session: &Session) -> Option<Value> {
    let method = req
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = req.get("params").unwrap_or(&Value::Null);

    // A message with no id is a notification and gets no reply. The only one this build acts on is
    // `notifications/cancelled`, a caller saying it has stopped waiting for a request or a subscription.
    let Some(id) = req.get("id").cloned() else {
        if method == "notifications/cancelled"
            && let Some(cancelled) = params.get("requestId")
        {
            subs::cancel(session.id, cancelled);
        }
        return None;
    };

    // An `initialize`-era client sends this with no `_meta`, so it is answered before the `_meta` check
    // below, or the client would hear only that a field is missing. The message names the version this
    // build speaks and the call that replaced the handshake, which is all such a client can act on.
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

    // Register the subscription and return. The request stays open: its reply is the notification
    // stream, and the acknowledgment is sent from `subs::listen`. It never reaches `begin`/`finish`, so
    // it holds no in-flight slot for as long as a page is watching.
    if method == "subscriptions/listen" {
        let (uris, lists) = watched(params);
        subs::listen(session.id, &id, uris, lists);
        return None;
    }

    // Record the request as in-flight and hand its cancel flag to the wire, so a running tool can see
    // a cancellation.
    let wire = Wire {
        cancelled: subs::begin(session.id, &id),
        ..wire
    };
    let door = session.door;

    let result = match method {
        "server/discover" => Ok(discover::<T>(door)),
        "ping" => Ok(json!({})),

        "tools/list" => feature::tools_list(door, params),
        "tools/call" => feature::tools_call(door, params, &wire),

        "resources/list" => feature::resources_list::<T>(door, params),
        "resources/templates/list" => feature::templates_list(door, params),
        "resources/read" => feature::resources_read::<T>(door, params, &wire),

        "prompts/list" => feature::prompts_list(door, params),
        "prompts/get" => feature::prompts_get(door, params, &wire),

        "completion/complete" => feature::complete(door, params, &wire),

        other => Err(Fault::new(
            METHOD_NOT_FOUND,
            format!("method not found: {other}"),
        )),
    };

    subs::finish(session.id, &id);
    // If the caller cancelled while this ran, say nothing more about the request; the protocol forbids
    // it. The flag is this request's own, so a half-closed connection, which is still owed its answer,
    // is never mistaken for a cancelled one.
    if wire.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }

    Some(match result {
        Ok(mut result) => {
            // These belong on every result, so they are added in the one place that wraps one, where no
            // method can forget them: the result kind, the server identity, and the caching hints for
            // the methods the protocol makes cacheable.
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

/// Check the `_meta` fields this protocol requires on every request, and build the [`Wire`] from them.
///
/// The daemon never reads the client's name or capabilities - it asks the client for nothing - but the
/// protocol makes `protocolVersion` and `clientCapabilities` mandatory, and a missing mandatory field
/// is worth refusing while the mistake is cheap. A version this build does not serve is refused with the
/// reserved code and the list of versions it does serve.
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

    // Progress and log level ride on each request in this protocol, so both are read here, per request.
    let logging = feature::wanted_level(meta.get(LOG_LEVEL).and_then(Value::as_str))?;
    // The level is remembered on the connection as well, because a log record this build sends outside
    // a request - one a backend sends through a `Peer` - has no request to carry a level. The most
    // recent level a connection asked for is the one it still wants.
    if let Some(level) = logging {
        subs::set_level(session.id, level);
    }
    Ok(Wire {
        tx: session.tx.clone(),
        conn: session.id,
        progress: meta.get(PROGRESS_TOKEN).cloned(),
        logging,
        cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    })
}

/// The versions, capabilities, and identity this daemon reports. `supportedVersions` names one, because
/// a client copies it into the `_meta` of every later request. `instructions` is this door's own text,
/// or the backend's when the door has none; it is omitted when there is neither, never sent as null,
/// which a strict client would reject.
fn discover<T: Mcp>(door: &Door) -> Value {
    let mut result = json!({
        "supportedVersions": [PROTOCOL],
        "capabilities": feature::capabilities(door),
    });
    if let Some(text) = door.instructions.or_else(T::instructions) {
        result["instructions"] = json!(text);
    }
    result
}

/// What a `subscriptions/listen` asked to be told about: the resource URIs, and which of the three
/// lists it wants to hear had changed.
///
/// A filter this daemon cannot serve is not merely ignored - `subs::listen` drops it from the
/// acknowledgement too, so what the client is told it will get is what it gets.
fn watched(params: &Value) -> (Vec<String>, subs::Lists) {
    let asked = |key: &str| {
        params
            .get("notifications")
            .and_then(|n| n.get(key))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let lists = subs::Lists {
        tools: asked("toolsListChanged"),
        resources: asked("resourcesListChanged"),
        prompts: asked("promptsListChanged"),
    };

    let uris = params
        .get("notifications")
        .and_then(|n| n.get("resourceSubscriptions"))
        .and_then(Value::as_array)
        .map(|uris| {
            uris.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    (uris, lists)
}

/// How long a client may treat a result as fresh, for the methods the protocol makes cacheable. `None`
/// means the method is not cacheable and its result carries no hint. A strict client refuses a cacheable
/// result that arrives without these, so this is a requirement, not advice. `resources/read` returns 0:
/// a resource is the thing that changes, and the daemon pushes the moment it does, so a cached copy would
/// show something already corrected.
fn ttl(method: &str) -> Option<u64> {
    match method {
        "server/discover"
        | "tools/list"
        | "resources/list"
        | "resources/templates/list"
        | "prompts/list" => Some(LIST_TTL),
        "resources/read" => Some(0),
        _ => None,
    }
}

/// The modern protocol carries client identity on each request instead of a handshake.
pub(crate) fn client_info(req: &Value, session: &Session) -> Option<Value> {
    if req.get("id").is_some()
        && req["method"] != "initialize"
        && declared(req.get("params").unwrap_or(&Value::Null), session).is_ok()
    {
        Some(req["params"]["_meta"]["io.modelcontextprotocol/clientInfo"].clone())
    } else {
        None
    }
}
