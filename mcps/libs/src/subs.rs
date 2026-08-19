//! Who is connected, and who is watching what.
//!
//! One entry per live connection, holding the sender its writer thread drains. A subscription is a uri
//! on that entry, so **a subscription means "someone is watching"**: [`changed`] reaches exactly the
//! pages that asked, and a daemon with no subscribers does no work for a page nobody has open.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, PoisonError};

struct Conn {
    id: u64,
    tx: Sender<Vec<u8>>,
    uris: Vec<String>,
}

/// A `Vec` rather than a `HashMap` because `Vec::new` is const — no lazy init, no dependency — and a
/// per-user daemon has a handful of connections, never thousands.
static CONNS: Mutex<Vec<Conn>> = Mutex::new(Vec::new());

fn conns() -> std::sync::MutexGuard<'static, Vec<Conn>> {
    // A poisoned registry must not take the daemon down with it: the worst case is one stale entry.
    CONNS.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn register(id: u64, tx: Sender<Vec<u8>>) {
    conns().push(Conn {
        id,
        tx,
        uris: Vec::new(),
    });
}

pub(crate) fn forget(id: u64) {
    conns().retain(|c| c.id != id);
}

pub(crate) fn subscribe(id: u64, uri: &str) {
    if let Some(c) = conns().iter_mut().find(|c| c.id == id)
        && !c.uris.iter().any(|u| u == uri)
    {
        c.uris.push(uri.to_owned());
    }
}

pub(crate) fn unsubscribe(id: u64, uri: &str) {
    if let Some(c) = conns().iter_mut().find(|c| c.id == id) {
        c.uris.retain(|u| u != uri);
    }
}

/// How many connections are attached. What a status card means by "sessions".
pub(crate) fn attached() -> usize {
    conns().len()
}

/// Tell every subscriber that a resource moved. Cheap and safe to call often — with no subscribers it
/// does nothing at all, which is the point.
pub fn changed(uri: &str) {
    let mut line = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/resources/updated",
        "params": { "uri": uri },
    })
    .to_string()
    .into_bytes();
    line.push(b'\n');

    // A closed channel means that connection's writer is already gone; `forget` will follow.
    for c in conns().iter().filter(|c| c.uris.iter().any(|u| u == uri)) {
        let _ = c.tx.send(line.clone());
    }
}
