//! Who is connected, what each one is watching, and what each one has running.
//!
//! One [`Conn`] per live connection, holding the channel its writer thread drains. On it sit the
//! subscriptions the connection opened and the requests it still has in flight. This is what
//! [`changed`] rests on: it sends only to the subscriptions that asked for a URI, so with nobody
//! subscribed the daemon does no work for a page nobody has open.
//!
//! One registry serves both protocols. A modern subscription carries the JSON-RPC id of the
//! `subscriptions/listen` that opened it. The older `resources/subscribe` has no id, and its URIs
//! collect on the one subscription whose id is `None`.

use std::process;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

#[cfg_attr(feature = "modern", allow(unused_imports))]
use crate::Level;

/// The `_meta` key that tells a client which of its subscriptions a notification belongs to.
pub(crate) const SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";

/// One subscription on one connection.
struct Listen {
    /// The JSON-RPC id of the `subscriptions/listen` that opened this, so each notification can name
    /// it. `None` is the implicit subscription the older `resources/subscribe` adds to, which has no
    /// id. It stays a [`Value`] because a JSON-RPC id may be a string or a number.
    id: Option<Value>,
    uris: Vec<String>,
}

/// One request in flight, and the flag that tells it to stop.
struct Running {
    id: Value,
    cancelled: Arc<AtomicBool>,
}

/// One live connection.
struct Conn {
    id: u64,
    /// The channel this connection's writer thread drains. Every notification for the connection is
    /// sent here.
    tx: Sender<Vec<u8>>,
    listens: Vec<Listen>,
    running: Vec<Running>,
    /// The lowest log level this connection asked for, set once by the older protocol's
    /// `logging/setLevel`. The newer protocol carries the level on each request, so it stays `None`
    /// there.
    #[cfg_attr(feature = "modern", allow(dead_code))]
    logging: Option<Level>,
}

/// A `Vec`, not a `HashMap`, so `Vec::new` can be `const`: the `static` needs no lazy init and no
/// dependency, and a per-user daemon never holds more than a handful of connections.
static CONNS: Mutex<Vec<Conn>> = Mutex::new(Vec::new());

/// Take the registry lock. A poisoned lock aborts the process.
///
/// A poisoned lock means a thread panicked while holding this registry, so what is behind it may be
/// half-written. Rust signals that once, and there is no way to earn the state back, so the daemon
/// stops rather than run on data it has just been told not to trust. Being strict is cheap here:
/// systemd owns the sockets, they outlive the process, the service restarts, and every client
/// reconnects.
///
/// This is the opposite of a panicking tool, which is caught and comes back as a failed call. That
/// panic is one caller's mistake on a thread that touched no shared state. A panic that may have left
/// this registry inconsistent is not something the daemon can step over.
fn conns() -> std::sync::MutexGuard<'static, Vec<Conn>> {
    CONNS.lock().unwrap_or_else(|_| {
        eprintln!(
            "mcp: a thread panicked while holding the connection registry, so its contents can no \
             longer be trusted. Stopping; systemd owns the sockets and will start a fresh daemon."
        );
        // abort, not exit: this is the one failure worth a core dump, and no cleanup should run on
        // state the language has just called untrustworthy.
        process::abort()
    })
}

/// A fresh id for the next connection. Monotonic, so two connections never collide in the registry.
pub(crate) fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Add a connection to the registry.
pub(crate) fn register(id: u64, tx: Sender<Vec<u8>>) {
    conns().push(Conn {
        id,
        tx,
        listens: Vec::new(),
        running: Vec::new(),
        logging: None,
    });
}

/// Drop a connection and everything recorded against it.
///
/// This does not cancel what the connection still has running, and that is deliberate. Reaching the
/// end of input means the peer will send nothing more; it does not mean the peer has gone. A one-shot
/// pipe closes its write half the moment its input ends and then waits for the reply, so cancelling
/// here would throw away the answer it is sitting there waiting for. Only [`cancel`] cancels, and only
/// a client saying so out loud triggers it.
pub(crate) fn forget(id: u64) {
    conns().retain(|c| c.id != id);
}

// ---- requests in flight ---------------------------------------------------------------------------

/// Record a request as in flight, and hand back the flag that tells it to stop.
pub(crate) fn begin(conn: u64, id: &Value) -> Arc<AtomicBool> {
    let cancelled = Arc::new(AtomicBool::new(false));
    if let Some(c) = conns().iter_mut().find(|c| c.id == conn) {
        c.running.push(Running {
            id: id.clone(),
            cancelled: Arc::clone(&cancelled),
        });
    }
    cancelled
}

/// Take a finished request off the in-flight list.
///
/// Whether its reply may still be sent is decided by the flag the request has held all along, not
/// here. The connection's entry may already be gone - the peer can close its write half while the work
/// runs - and a reply owed to a half-closed connection is still owed.
pub(crate) fn finish(conn: u64, id: &Value) {
    if let Some(c) = conns().iter_mut().find(|c| c.id == conn)
        && let Some(at) = c.running.iter().position(|r| &r.id == id)
    {
        c.running.remove(at);
    }
}

/// The caller gave up on a request, or on a subscription. One notification names both, because a
/// subscription is a request too: this drops the matching subscription and flags the matching in-flight
/// request to stop.
pub(crate) fn cancel(conn: u64, id: &Value) {
    let mut conns = conns();
    let Some(c) = conns.iter_mut().find(|c| c.id == conn) else {
        return;
    };
    c.listens.retain(|l| l.id.as_ref() != Some(id));
    if let Some(at) = c.running.iter().position(|r| &r.id == id) {
        let r = c.running.remove(at);
        r.cancelled.store(true, Ordering::Relaxed);
    }
}

// ---- logging --------------------------------------------------------------------------------------

/// Remember the level this connection asked to hear, for the protocol that asks once.
#[cfg(not(feature = "modern"))]
pub(crate) fn set_level(conn: u64, level: Level) {
    if let Some(c) = conns().iter_mut().find(|c| c.id == conn) {
        c.logging = Some(level);
    }
}

/// The level this connection asked to hear, or `None`.
#[cfg(not(feature = "modern"))]
pub(crate) fn level(conn: u64) -> Option<Level> {
    conns()
        .iter()
        .find(|c| c.id == conn)
        .and_then(|c| c.logging)
}

// ---- subscriptions --------------------------------------------------------------------------------

/// Register a subscription and acknowledge it, both under the one lock.
///
/// The acknowledgment must be the first message the client sees on this subscription. A [`changed`] on
/// another thread could otherwise arrive first, which the protocol forbids. Sending into an unbounded
/// channel never blocks, so holding the lock across the send is safe.
#[cfg(feature = "modern")]
pub(crate) fn listen(conn: u64, id: &Value, uris: Vec<String>) {
    let mut conns = conns();
    let Some(c) = conns.iter_mut().find(|c| c.id == conn) else {
        return;
    };
    let ack = acknowledged(id, &uris);
    c.listens.push(Listen {
        id: Some(id.clone()),
        uris,
    });
    let _ = c.tx.send(ack);
}

/// The `notifications/subscriptions/acknowledged` line for one subscription.
///
/// It names only the notification types this daemon honours. A door's lists are `const` and never
/// change, so claiming `toolsListChanged` would promise a notification the daemon can never send. A type
/// it does not serve is left out, never set to false.
#[cfg(feature = "modern")]
fn acknowledged(id: &Value, uris: &[String]) -> Vec<u8> {
    let mut notifications = json!({});
    if !uris.is_empty() {
        notifications["resourceSubscriptions"] = json!(uris);
    }
    notification(
        "notifications/subscriptions/acknowledged",
        json!({ "_meta": { SUBSCRIPTION_ID: id }, "notifications": notifications }),
    )
}

/// Add a URI to this connection's implicit subscription, creating that subscription on first use.
#[cfg(not(feature = "modern"))]
pub(crate) fn subscribe(id: u64, uri: &str) {
    let mut conns = conns();
    let Some(c) = conns.iter_mut().find(|c| c.id == id) else {
        return;
    };
    let listen = match c.listens.iter_mut().position(|l| l.id.is_none()) {
        Some(at) => &mut c.listens[at],
        None => {
            c.listens.push(Listen {
                id: None,
                uris: Vec::new(),
            });
            c.listens.last_mut().expect("just pushed")
        }
    };
    if !listen.uris.iter().any(|u| u == uri) {
        listen.uris.push(uri.to_owned());
    }
}

/// Remove a URI from this connection's implicit subscription.
#[cfg(not(feature = "modern"))]
pub(crate) fn unsubscribe(id: u64, uri: &str) {
    if let Some(c) = conns().iter_mut().find(|c| c.id == id)
        && let Some(l) = c.listens.iter_mut().find(|l| l.id.is_none())
    {
        l.uris.retain(|u| u != uri);
    }
}

/// How many connections are open. This is the number the status card reports.
///
/// Not a count of sessions: the protocol is stateless, one client may open several connections, and
/// unrelated work may share one. What the daemon can honestly report is how many are open.
pub(crate) fn connections() -> usize {
    conns().len()
}

/// Tell every subscriber of `uri` that it changed. With no subscribers the loop does nothing, so a tool
/// can call it whenever it might have changed the resource.
///
/// One connection may hold several subscriptions, and each one that watches this URI gets its own
/// notification carrying its own id. That is what lets a client tell them apart on one channel.
pub fn changed(uri: &str) {
    // A send into a closed channel just fails; that connection's writer is already gone and `forget`
    // is about to drop the entry.
    for c in conns().iter() {
        for l in c.listens.iter().filter(|l| l.uris.iter().any(|u| u == uri)) {
            let _ = c.tx.send(updated(uri, l.id.as_ref()));
        }
    }
}

/// One `notifications/resources/updated` line. The `_meta` is absent, never null, when the subscription
/// has no id - an optional field a strict client would reject as a type error.
fn updated(uri: &str, id: Option<&Value>) -> Vec<u8> {
    let mut params = json!({ "uri": uri });
    if let Some(id) = id {
        params["_meta"] = json!({ SUBSCRIPTION_ID: id });
    }
    notification("notifications/resources/updated", params)
}

/// Serialise one message and frame it the way the wire expects: one JSON object, one newline. Every
/// message the daemon writes goes through here, so the framing is defined once.
pub(crate) fn line(v: Value) -> Vec<u8> {
    let mut bytes = v.to_string().into_bytes();
    bytes.push(b'\n');
    bytes
}

/// One JSON-RPC notification, framed. A notification carries no id, because nobody answers it.
pub(crate) fn notification(method: &str, params: Value) -> Vec<u8> {
    line(json!({ "jsonrpc": "2.0", "method": method, "params": params }))
}
