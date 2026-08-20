//! Who is connected, what each one is watching, and what each one has running.
//!
//! One entry per live connection, holding the sender its writer thread empties. On that entry sit the
//! subscriptions it opened and the requests it still has in flight. That underlies the rule the whole
//! design rests on: **a subscription is evidence someone is watching**. [`changed`] sends only to the
//! subscriptions that asked, so when nobody is subscribed the daemon does no work for a page nobody
//! has open.
//!
//! A subscription carries the JSON-RPC id of the `subscriptions/listen` request that opened it. The
//! `resources/subscribe` method of the older protocol has no such id, and its uris collect on the one
//! entry whose id is `None`. One structure serves both dispatchers, so nothing here is built twice.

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
    /// The JSON-RPC id of the `subscriptions/listen` request that opened this subscription. A
    /// JSON-RPC id is a string or a number, so it stays a [`Value`] and is never parsed into a
    /// number. `None` marks the implicit subscription that `resources/subscribe` adds to, which has
    /// no id and gets no `_meta`.
    id: Option<Value>,
    uris: Vec<String>,
}

/// One request this connection has running, and the flag that tells it to stop.
struct Running {
    id: Value,
    cancelled: Arc<AtomicBool>,
}

struct Conn {
    id: u64,
    tx: Sender<Vec<u8>>,
    listens: Vec<Listen>,
    running: Vec<Running>,
    /// The lowest level of log record this connection has asked for. Only the older protocol sets it,
    /// with `logging/setLevel`; the newer one carries the level on each request instead, so this stays
    /// empty there.
    #[cfg_attr(feature = "modern", allow(dead_code))]
    logging: Option<Level>,
}

/// A `Vec`, not a `HashMap`: `Vec::new` is `const`, so this `static` needs no `OnceLock`, no
/// initialiser, and no dependency - and a per-user daemon never holds more than a handful of entries.
static CONNS: Mutex<Vec<Conn>> = Mutex::new(Vec::new());

/// # Why a poisoned lock ends the process
///
/// A poisoned lock means a thread panicked while holding this registry, so what is behind it may be
/// half-written. Rust gives that signal once and there is no way to earn the state back. Carrying on
/// with data the language has just told us not to trust is how a small fault becomes a strange one an
/// hour later.
///
/// It is safe to be strict here, and it costs little: the sockets belong to systemd and outlive the
/// process, the service restarts, and every client reconnects. Losing what was in memory is what a
/// restart is *for*.
///
/// This is a different case from a tool that panics. That is one caller's logic error, on a thread
/// that touched no shared state, and it comes back as a failed call - the daemon is shared by every
/// agent session and the page, so one bad argument may not take everyone down. The line is drawn where
/// the evidence is: a panic in a leaf call is confined, a panic that may have left shared state
/// inconsistent is not.
fn conns() -> std::sync::MutexGuard<'static, Vec<Conn>> {
    CONNS.lock().unwrap_or_else(|_| {
        eprintln!(
            "mcp: a thread panicked while holding the connection registry, so its contents can no \
             longer be trusted. Stopping; systemd owns the sockets and will start a fresh daemon."
        );
        // `abort`, not `exit`: this is the one failure worth a core dump, and it cannot run any
        // cleanup that depends on the state we have just declared untrustworthy.
        process::abort()
    })
}

pub(crate) fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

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
/// This does **not** cancel what the connection still has running, and that is deliberate. The reader
/// reaching end of input means the peer will send nothing more; it does not mean the peer has gone. A
/// one-shot pipe closes its write half the moment the input ends and then waits for the answer, so
/// treating that as a cancellation would throw away the reply it is sitting there waiting for.
///
/// Only [`cancel`] cancels, and only a client saying so out loud triggers it.
pub(crate) fn forget(id: u64) {
    conns().retain(|c| c.id != id);
}

// ---- requests in flight ------------------------------------------------------------------------------

/// Record a request as running, and hand back the flag that tells it to stop.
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

/// The request has answered; take it off the list.
///
/// Whether the reply may still be sent is answered by the flag the request thread has held all along,
/// not by anything here. The connection's entry may already be gone - the peer can close its write
/// half while the work is still running - and a reply owed to a half-closed connection is still owed.
pub(crate) fn finish(conn: u64, id: &Value) {
    if let Some(c) = conns().iter_mut().find(|c| c.id == conn)
        && let Some(at) = c.running.iter().position(|r| &r.id == id)
    {
        c.running.remove(at);
    }
}

/// The caller has given up on a request, or on a subscription - the same notification names both,
/// because both are requests.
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

// ---- logging -----------------------------------------------------------------------------------------

/// Remember what this connection asked to hear about, for the protocol that asks once.
#[cfg(not(feature = "modern"))]
pub(crate) fn set_level(conn: u64, level: Level) {
    if let Some(c) = conns().iter_mut().find(|c| c.id == conn) {
        c.logging = Some(level);
    }
}

#[cfg(not(feature = "modern"))]
pub(crate) fn level(conn: u64) -> Option<Level> {
    conns()
        .iter()
        .find(|c| c.id == conn)
        .and_then(|c| c.logging)
}

// ---- subscriptions -----------------------------------------------------------------------------------

/// Register a subscription and acknowledge it, both under the one lock.
///
/// The acknowledgment must be the first message the client sees on this subscription. A [`changed`] on
/// another thread would otherwise arrive first, which the protocol forbids. `Sender::send` on an
/// unbounded channel never blocks, so holding the lock across it is safe, and [`changed`] already sends
/// while holding it.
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

/// One `notifications/subscriptions/acknowledged` line.
///
/// It names only the notification types this daemon honours. A door's tools, resources and prompts are
/// `const` slices and can never change, so a claim to `toolsListChanged` or `promptsListChanged` would
/// be a claim the daemon could never meet. A type it does not serve is left out, never set false.
#[cfg(feature = "modern")]
fn acknowledged(id: &Value, uris: &[String]) -> Vec<u8> {
    let mut notifications = json!({});
    if !uris.is_empty() {
        notifications["resourceSubscriptions"] = json!(uris);
    }
    line(json!({
        "jsonrpc": "2.0",
        "method": "notifications/subscriptions/acknowledged",
        "params": { "_meta": { SUBSCRIPTION_ID: id }, "notifications": notifications },
    }))
}

/// Add a uri to the connection's implicit subscription, creating that subscription on first use.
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

/// Remove a uri from the connection's implicit subscription.
#[cfg(not(feature = "modern"))]
pub(crate) fn unsubscribe(id: u64, uri: &str) {
    if let Some(c) = conns().iter_mut().find(|c| c.id == id)
        && let Some(l) = c.listens.iter_mut().find(|l| l.id.is_none())
    {
        l.uris.retain(|u| u != uri);
    }
}

/// Number of open connections - what a status card reports.
///
/// This is not a count of sessions. The protocol is stateless: a connection carries no conversation
/// and no identity, one client may open several, and unrelated work may share one. What the daemon can
/// honestly report is how many are open, so that is what it is called.
pub(crate) fn connections() -> usize {
    conns().len()
}

/// Notify the subscribers of a resource that it changed. Cheap and safe to call often - with no
/// subscribers the fan-out loop never runs - so err on the side of calling it.
///
/// One connection may hold several subscriptions, and each one that asked for this uri gets its own
/// notification carrying its own id. That is what lets a client tell them apart on a single channel.
pub fn changed(uri: &str) {
    // A send into a closed channel simply fails; that connection's writer is already gone and
    // `forget` is about to drop the entry.
    for c in conns().iter() {
        for l in c.listens.iter().filter(|l| l.uris.iter().any(|u| u == uri)) {
            let _ = c.tx.send(updated(uri, l.id.as_ref()));
        }
    }
}

/// One `notifications/resources/updated` line. The `_meta` is absent, never null, when the
/// subscription has no id: an optional field that a strict client reads as a type error is how a
/// whole message gets refused.
fn updated(uri: &str, id: Option<&Value>) -> Vec<u8> {
    let mut params = json!({ "uri": uri });
    if let Some(id) = id {
        params["_meta"] = json!({ SUBSCRIPTION_ID: id });
    }
    line(json!({
        "jsonrpc": "2.0",
        "method": "notifications/resources/updated",
        "params": params,
    }))
}

fn line(v: Value) -> Vec<u8> {
    let mut bytes = v.to_string().into_bytes();
    bytes.push(b'\n');
    bytes
}
