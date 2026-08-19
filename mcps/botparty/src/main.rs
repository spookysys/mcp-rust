//! A guest list, which is the smallest thing that demonstrates why any of this is per-user: every agent
//! session talks to this one process, so a guest who joins in one session is visible in all the others,
//! and to a page at the same time. A per-session server cannot do that, and that is the whole point.
//!
//! What it grows into: a room where every live agent session is present, can say what it is doing, can
//! read its own transcript, and — with or without asking, which is an open experiment — each other's.

use std::sync::Mutex;

use mcp::{Ctx, Mcp, Resource, Tool, Value, json};

/// One daemon per user, so shared state is honestly a `static`.
static GUESTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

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
    // Do not hold the lock across the notification: a subscriber's reader may call straight back in.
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

const TOOLS: &[Tool] = &[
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

/// The same list as data rather than prose, so a page can render it and subscribe to it. A subscription
/// is what tells this daemon anyone is watching at all.
const RESOURCES: &[Resource] = &[Resource::new(
    GUESTS_URI,
    "guests",
    "Everyone currently at the party.",
    |_| Ok(json!({ "guests": guest_list()? }).to_string()),
)];

struct Botparty;

impl Mcp for Botparty {
    const NAME: &'static str = "botparty";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn tools() -> &'static [Tool] {
        TOOLS
    }

    fn resources() -> &'static [Resource] {
        RESOURCES
    }

    fn status() -> Value {
        json!({ "guests": guest_list().map(|g| g.len()).unwrap_or(0) })
    }
}

fn main() -> ! {
    mcp::run::<Botparty>()
}
