//! Tracks the live connections and what each one is subscribed to.
//!
//! Each entry pairs a connection with the sender its writer thread empties, and a subscription is just
//! a uri recorded on that entry. That underlies the rule the whole design rests on: **a subscription is
//! evidence someone is watching**. [`changed`] fans out only to the entries that asked, so when nobody
//! is subscribed the daemon does zero work for a page nobody has open.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, PoisonError};

struct Conn {
    id: u64,
    tx: Sender<Vec<u8>>,
    uris: Vec<String>,
}

/// A `Vec`, not a `HashMap`: `Vec::new` is `const`, so this `static` needs no `OnceLock`, no
/// initialiser, and no dependency — and a per-user daemon never holds more than a handful of entries.
static CONNS: Mutex<Vec<Conn>> = Mutex::new(Vec::new());

fn conns() -> std::sync::MutexGuard<'static, Vec<Conn>> {
    // If a thread panicked while holding the lock, use the poisoned guard anyway: daemon survival
    // beats registry hygiene, and the damage is bounded at one stale entry.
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

/// Number of live connections — what a status card reports as `sessions`.
pub(crate) fn attached() -> usize {
    conns().len()
}

/// Notify the subscribers of a resource that it changed. Cheap and safe to call often — with no
/// subscribers the fan-out loop never runs — so err on the side of calling it.
pub fn changed(uri: &str) {
    let mut line = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/resources/updated",
        "params": { "uri": uri },
    })
    .to_string()
    .into_bytes();
    line.push(b'\n');

    // A send into a closed channel simply fails; that connection's writer is already gone and
    // `forget` is about to drop the entry.
    for c in conns().iter().filter(|c| c.uris.iter().any(|u| u == uri)) {
        let _ = c.tx.send(line.clone());
    }
}
