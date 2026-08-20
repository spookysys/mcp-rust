//! A guest list — deliberately the smallest thing that still proves the per-user design: every agent
//! session talks to this one process, so a guest joining in one session is already visible in every
//! other, and in a page, at the same instant. A per-session server simply cannot do that; that is the
//! whole point.
//!
//! The plan is to grow it into a chat room for **active** agent sessions, with peer-to-peer messages
//! between them, and access to the transcripts of both live and inactive sessions.

use std::sync::Mutex;

use mcp::{Ctx, Door, Mcp, Resource, Tool, Value, json};

/// Per-user daemon means the data belongs to one person only, so a plain `static` is honest state.
static GUESTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static TOPIC: Mutex<String> = Mutex::new(String::new());

const GUESTS_URI: &str = "mcp://guests";

fn guest_list() -> Result<Vec<String>, String> {
    Ok(GUESTS
        .lock()
        .map_err(|_| "the guest list is poisoned")?
        .clone())
}

fn join(ctx: &Ctx) -> Result<String, String> {
    let name = ctx.str("name")?;
    let mut guests = GUESTS.lock().map_err(|_| "the guest list is poisoned")?;
    if guests.iter().any(|g| g == name) {
        return Ok(format!("{name} is already here"));
    }
    guests.push(name.to_owned());
    let here = guests.join(", ");
    let count = guests.len();
    // Notify with the lock released. A subscriber's reader can re-enter this same function to fetch
    // the list, and calling `changed` while locked would deadlock against that read.
    drop(guests);
    mcp::changed(GUESTS_URI);
    mcp::changed(mcp::STATUS);
    Ok(format!("hello {name} — {count} at the party: {here}"))
}

fn leave(ctx: &Ctx) -> Result<String, String> {
    let name = ctx.str("name")?;
    let mut guests = GUESTS.lock().map_err(|_| "the guest list is poisoned")?;
    let was = guests.len();
    guests.retain(|g| g != name);
    let left = guests.len() != was;
    drop(guests);
    if left {
        mcp::changed(GUESTS_URI);
        mcp::changed(mcp::STATUS);
        Ok(format!("{name} left"))
    } else {
        Ok(format!("{name} was not here"))
    }
}

fn guests(_: &Ctx) -> Result<String, String> {
    let guests = guest_list()?;
    Ok(if guests.is_empty() {
        "nobody yet".to_owned()
    } else {
        guests.join(", ")
    })
}

/// On the `admin` door: what a room is about is a person's call, not a thing an agent should reword
/// after misreading a sentence. The single string field also drives the generated form.
fn set_topic(ctx: &Ctx) -> Result<String, String> {
    let text = ctx.str("topic")?;
    *TOPIC.lock().map_err(|_| "the topic is poisoned")? = text.to_owned();
    mcp::changed(mcp::STATUS);
    Ok(format!("the topic is now {text:?}"))
}

/// The most pointed justification for separate doors at all: emptying the room is destructive, so a
/// person is allowed and an agent is not. No arguments, hence a one-button form.
fn clear(_: &Ctx) -> Result<String, String> {
    let mut guests = GUESTS.lock().map_err(|_| "the guest list is poisoned")?;
    let had = guests.len();
    guests.clear();
    drop(guests);
    mcp::changed(GUESTS_URI);
    mcp::changed(mcp::STATUS);
    Ok(format!("sent {had} guest(s) home"))
}

const EVERYDAY: &[Tool] = &[
    Tool::new(
        "join",
        "Join the party. Everyone else sees you, in every session.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "What to call you in the room." }
                },
                "required": ["name"]
            })
        },
        join,
    ),
    Tool::new(
        "guests",
        "Who is at the party.",
        || json!({ "type": "object" }),
        guests,
    ),
    Tool::new(
        "leave",
        "Leave the party.",
        || {
            json!({
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"]
            })
        },
        leave,
    ),
];

/// The knobs a person turns, which is what makes them the whole of the `admin` door — the page opens
/// it and renders a form for each, with nothing to filter out.
const SETTINGS: &[Tool] = &[
    Tool::new(
        "set_topic",
        "Set what the room is about.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "topic": { "type": "string", "description": "What the room is about." }
                },
                "required": ["topic"]
            })
        },
        set_topic,
    ),
    Tool::new(
        "clear",
        "Send everyone home and empty the guest list.",
        || json!({ "type": "object" }),
        clear,
    ),
];

/// The guest list exposed as data, so a page can render it and — crucially — subscribe to it. The
/// subscription is what makes this daemon do any work at all.
const RESOURCES: &[Resource] = &[Resource::new(
    GUESTS_URI,
    "guests",
    "Everyone currently at the party.",
    |_| Ok(json!({ "guests": guest_list()? }).to_string()),
)];

/// Botparty keeps a bare door, so `mcp_shim botparty` reaches the party itself and the settings sit
/// behind their own socket. Both can read the guest list; only one can empty it.
const DOORS: &[Door] = &[
    Door::new(None, EVERYDAY).reading(RESOURCES),
    Door::new(Some("admin"), SETTINGS).reading(RESOURCES),
];

struct Botparty;

impl Mcp for Botparty {
    const NAME: &'static str = "botparty";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn doors() -> &'static [Door] {
        DOORS
    }

    fn status() -> Value {
        let topic = TOPIC.lock().map(|t| t.clone()).unwrap_or_default();
        json!({
            "guests": guest_list().map(|g| g.len()).unwrap_or(0),
            "topic": if topic.is_empty() { "nothing in particular".to_owned() } else { topic },
        })
    }
}

fn main() -> ! {
    mcp::run::<Botparty>()
}
