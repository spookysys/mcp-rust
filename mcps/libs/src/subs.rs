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

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};

use crate::Door;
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
    /// Which `list_changed` notifications this subscription asked for. The newer protocol carries them
    /// as filters on `subscriptions/listen`; the older one has no such request, so nothing sets them
    /// and the door's capability is the opt-in instead.
    #[cfg_attr(not(feature = "modern"), allow(dead_code))]
    lists: Lists,
}

/// The three list-changed filters a `subscriptions/listen` may carry.
///
/// The older protocol has no such request, so nothing there ever sets one: its opt-in is the door's
/// `listChanged` capability instead. The fields are still declared on both builds so that one `Listen`
/// serves both eras.
#[derive(Clone, Copy, Default)]
#[cfg_attr(not(feature = "modern"), allow(dead_code))]
pub(crate) struct Lists {
    pub tools: bool,
    pub resources: bool,
    pub prompts: bool,
}

impl Lists {
    /// Whether this subscription asked for one kind.
    #[cfg_attr(not(feature = "modern"), allow(dead_code))]
    fn wants(&self, which: Which) -> bool {
        match which {
            Which::Tools => self.tools,
            Which::Resources => self.resources,
            Which::Prompts => self.prompts,
        }
    }
}

/// One request in flight, and the flag that tells it to stop.
struct Running {
    id: Value,
    cancelled: Arc<AtomicBool>,
}

/// One live connection.
struct Conn {
    id: u64,
    process_id: Option<u32>,
    /// The door this connection arrived on, fixed by the socket that accepted it. A list change is
    /// announced only to the connections that could see it, which is what keeps the daemon's
    /// notifications inside the capabilities each door reported at its handshake.
    door: &'static Door,
    /// The channel this connection's writer thread drains. Every notification for the connection is
    /// sent here.
    tx: Sender<Vec<u8>>,
    listens: Vec<Listen>,
    running: Vec<Running>,
    /// The lowest log level this connection asked for: set once by the older protocol's
    /// `logging/setLevel`, and kept from the latest request by the newer one. It is what a log record
    /// sent outside a request is filtered against; see [`crate::Peer::log`].
    logging: Option<Level>,
}

/// A `Vec`, not a `HashMap`, so `Vec::new` can be `const`: the `static` needs no lazy init and no
/// dependency, and a per-user daemon never holds more than a handful of connections.
static CONNS: Mutex<Vec<Conn>> = Mutex::new(Vec::new());

/// Take the registry lock. A poisoned lock stops the daemon, the same as any other.
///
/// The registry is the strongest case for that policy: it holds the live channels to the writer
/// threads and the subscriptions sitting on them, and none of that can be rebuilt by guessing. See
/// [`crate::lock`], which is the same answer for a backend's own state.
fn conns() -> std::sync::MutexGuard<'static, Vec<Conn>> {
    CONNS
        .lock()
        .unwrap_or_else(|_| crate::poisoned("the connection registry"))
}

/// A fresh id for the next connection. Monotonic, so two connections never collide in the registry.
pub(crate) fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Add a connection to the registry.
pub(crate) fn register(id: u64, tx: Sender<Vec<u8>>, door: &'static Door) {
    conns().push(Conn {
        id,
        process_id: None,
        door,
        tx,
        listens: Vec::new(),
        running: Vec::new(),
        logging: None,
    });
}

/// Store the operating system's peer identity before the first request arrives.
pub(crate) fn set_process_id(id: u64, process_id: Option<u32>) {
    if let Some(conn) = conns().iter_mut().find(|conn| conn.id == id) {
        conn.process_id = process_id;
    }
}

pub(crate) fn process_id(id: u64) -> Option<u32> {
    conns()
        .iter()
        .find(|conn| conn.id == id)
        .and_then(|conn| conn.process_id)
}

pub(crate) fn channel(id: u64) -> bool {
    conns()
        .iter()
        .any(|conn| conn.id == id && conn.door.channel)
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

/// Remember the level this connection asked to hear.
///
/// The older protocol asks once, with `logging/setLevel`. The newer one carries the level on each
/// request, and the latest of those is kept here too, because a backend can send a log record outside
/// a request - see [`crate::Peer::log`] - and then the latest level is the one in force.
pub(crate) fn set_level(conn: u64, level: Level) {
    if let Some(c) = conns().iter_mut().find(|c| c.id == conn) {
        c.logging = Some(level);
    }
}

/// The level this connection asked to hear, or `None`.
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
pub(crate) fn listen(conn: u64, id: &Value, uris: Vec<String>, asked: Lists) {
    let mut conns = conns();
    let Some(c) = conns.iter_mut().find(|c| c.id == conn) else {
        return;
    };
    // Acknowledge only what this door can really send. A door whose lists are all `const` cannot send
    // a list change however keenly the subscription asked for one.
    let can = Lists {
        tools: asked.tools && c.door.tools.is_asked(),
        resources: asked.resources && c.door.resources.is_asked(),
        prompts: asked.prompts && c.door.prompts.is_asked(),
    };
    let ack = acknowledged(id, &uris, can);
    c.listens.push(Listen {
        id: Some(id.clone()),
        uris,
        lists: can,
    });
    let _ = c.tx.send(ack);
}

/// The `notifications/subscriptions/acknowledged` line for one subscription.
///
/// It names only what this daemon will really send for this subscription, and a type it will not send
/// is left out rather than set to false.
///
/// This is a contract, so it has to be exact in both directions. Naming a filter the daemon ignores
/// would have a client believe a promise nobody kept; leaving out one it then sends would have the
/// daemon contradict what it had just said. So a list is named here only when the subscription asked
/// for it and the door can actually serve it, and [`relist`] sends to exactly the subscriptions named.
#[cfg(feature = "modern")]
fn acknowledged(id: &Value, uris: &[String], can: Lists) -> Vec<u8> {
    let mut notifications = json!({});
    if !uris.is_empty() {
        notifications["resourceSubscriptions"] = json!(uris);
    }
    if can.tools {
        notifications["toolsListChanged"] = json!(true);
    }
    if can.resources {
        notifications["resourcesListChanged"] = json!(true);
    }
    if can.prompts {
        notifications["promptsListChanged"] = json!(true);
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
                lists: Lists::default(),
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

/// Send one already-framed message to one connection.
///
/// This is how a backend speaks to a connection long after the request that introduced it. `false` means
/// the connection is gone: its entry has left the registry, or its writer has stopped and the channel
/// with it.
pub(crate) fn notify_to(conn: u64, line: Vec<u8>) -> bool {
    conns()
        .iter()
        .find(|c| c.id == conn)
        .is_some_and(|c| c.tx.send(line).is_ok())
}

/// Whether a connection is still in the registry.
pub(crate) fn alive(conn: u64) -> bool {
    conns().iter().any(|c| c.id == conn)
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

// ---- lists that change ------------------------------------------------------------------------------

/// The doors this daemon serves, remembered at startup.
///
/// [`relist`] needs them and is called from places the backend type does not reach, so the doors are
/// kept here rather than threaded through every call site.
static DOORS: OnceLock<&'static [Door]> = OnceLock::new();

/// The shape each asked-for list had when it was last looked at, so a change can be told from a
/// repeat. Keyed by the door's place in `DOORS` and which of its lists this is.
static SHAPES: Mutex<Option<HashMap<(usize, Which), u64>>> = Mutex::new(None);

/// Which of a door's lists a shape belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Which {
    Tools,
    Resources,
    Prompts,
}

fn shapes() -> std::sync::MutexGuard<'static, Option<HashMap<(usize, Which), u64>>> {
    SHAPES
        .lock()
        .unwrap_or_else(|_| crate::poisoned("the record of which lists have changed"))
}

/// Remember the doors, and take the first reading of every list that is asked for.
///
/// The first reading is what makes [`relist`] silent at startup: it records each shape without
/// announcing, so the first announcement is a real change and not the daemon noticing itself.
pub(crate) fn watch_lists(doors: &'static [Door]) {
    let _ = DOORS.set(doors);
    relist();
}

/// Ask every list that is asked for whether it still holds what it held, and tell every connection
/// about the ones that moved.
///
/// The lib calls this after every `tools/call`, which is the only request that can change anything, so
/// a backend does not have to remember to announce. Call it by hand only when something changes
/// outside a tool call - a background thread that discovered a new account, say.
///
/// Nothing is sent for a list that is fixed, nothing for one that came back the same, and nothing to a
/// connection on another door. That last one matters: a door reports its own capabilities at the
/// handshake, so a door whose lists are all fixed promises no `listChanged`, and sending it one anyway
/// would be the daemon speaking outside what it had just declared.
pub fn relist() {
    let Some(doors) = DOORS.get() else {
        return;
    };
    for (at, door) in doors.iter().enumerate() {
        if door.tools.is_asked() {
            let now = shape(door.tools.now().iter().map(|t| t.name));
            moved(
                door,
                at,
                Which::Tools,
                now,
                "notifications/tools/list_changed",
            );
        }
        if door.resources.is_asked() {
            let now = shape(door.resources.now().iter().map(|r| r.uri));
            moved(
                door,
                at,
                Which::Resources,
                now,
                "notifications/resources/list_changed",
            );
        }
        if door.prompts.is_asked() {
            let now = shape(door.prompts.now().iter().map(|p| p.name));
            moved(
                door,
                at,
                Which::Prompts,
                now,
                "notifications/prompts/list_changed",
            );
        }
    }
}

/// Record a list's shape, and announce it if this is not the first look and it differs.
fn moved(door: &'static Door, at: usize, which: Which, now: u64, method: &str) {
    let announce = {
        let mut shapes = shapes();
        let seen = shapes.get_or_insert_with(HashMap::new);
        match seen.insert((at, which), now) {
            // The first look, taken at startup. Nobody has listed yet, so nobody is behind.
            None => false,
            Some(before) => before != now,
        }
    };
    if announce {
        // Only this door's connections. Every `Door` is `'static` and each connection holds the one the
        // kernel handed it, so comparing the addresses is exact.
        for c in conns().iter().filter(|c| std::ptr::eq(c.door, door)) {
            if wanted(c, which) {
                let _ = c.tx.send(notification(method, json!({})));
            }
        }
    }
}

/// Whether this connection is owed a `list_changed` for one kind.
///
/// The two eras ask for it differently, which is the whole of the difference here. The newer one names
/// the lists it wants on `subscriptions/listen`, and the daemon acknowledged exactly those, so exactly
/// those are sent. The older one has no such request: its opt-in is the `listChanged` capability the
/// door reported at the handshake, so every connection on a door that declared it is owed one.
#[cfg(feature = "modern")]
fn wanted(c: &Conn, which: Which) -> bool {
    c.listens.iter().any(|l| l.lists.wants(which))
}

#[cfg(not(feature = "modern"))]
fn wanted(_: &Conn, _: Which) -> bool {
    true
}

/// What a list holds, as one number. Names in order, which is what a client would see change.
///
/// It does not cover a description or a schema that changed while the names stayed put. `list_changed`
/// is about the list, and comparing whole entries is not possible anyway: two of a tool's fields are
/// function pointers, and what they return is not knowable without calling them.
fn shape<'a>(names: impl Iterator<Item = &'a str>) -> u64 {
    let mut hasher = DefaultHasher::new();
    for name in names {
        name.hash(&mut hasher);
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// A door no connection really arrived on. The registry only needs something to point at.
    static DOOR: Door = Door::new(None, &[]);

    /// What a backend does through a `Peer`: send to one connection by name, long after the call that
    /// introduced it, and learn from the answer whether the connection is still there.
    #[test]
    fn a_message_reaches_the_named_connection_and_a_forgotten_one_is_gone() {
        let (tx, rx) = mpsc::channel();
        register(9001, tx, &DOOR);

        assert!(alive(9001));
        assert!(notify_to(9001, b"one\n".to_vec()));
        assert_eq!(rx.try_recv().expect("the line"), b"one\n");
        assert!(!notify_to(9003, b"nowhere\n".to_vec()));

        forget(9001);
        assert!(!alive(9001));
        assert!(!notify_to(9001, b"too late\n".to_vec()));
    }

    /// The level a connection asked for is kept, because a log record sent outside a request has no
    /// request to carry a level on.
    #[test]
    fn a_connection_remembers_the_log_level_it_asked_for() {
        let (tx, _rx) = mpsc::channel();
        register(9002, tx, &DOOR);

        assert_eq!(level(9002), None);
        set_level(9002, Level::Warning);
        assert_eq!(level(9002), Some(Level::Warning));

        forget(9002);
    }
}
