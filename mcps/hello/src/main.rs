//! The smallest backend worth running: three tools over two doors, and no other feature.
//!
//! Almost every MCP server in the world serves tools and stops there. `mcps/demo` shows one example of
//! every feature the lib serves, which makes it long; this one shows the common case, which makes it
//! short. Copy whichever is nearer to what you are building.
//!
//! What is missing here is missing on purpose: no resource, no template, no prompt, no `status` fields
//! and no instructions. Each of those has a default in the lib, so a backend that does not want one
//! writes nothing at all. The `mcp://status` resource is still served, because every door gets it for
//! free.

use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use mcp::{Ctx, Door, Hints, Mcp, Out, Tool, json};

/// The moment the daemon started, which every `uptime` call measures from.
static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);

/// The word `greet` says. The admin door sets it, the everyday door only uses it, and both doors reach
/// this one daemon - which is the whole reason the two doors are worth having.
static GREETING: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new("Hello".to_owned()));

fn greeting() -> std::sync::MutexGuard<'static, String> {
    GREETING.lock().expect("the greeting lock is poisoned")
}

// ---- Tool handlers --------------------------------------------------------------------------------

/// Greets somebody by name.
fn greet(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("name")?;
    Ok(format!("{}, {name}!", greeting()).into())
}

/// Says how long this daemon has been running. The unit is the SI symbol, which is right for one
/// second and for a thousand, so the answer needs no test for the plural.
fn uptime(_: &Ctx) -> Result<Out, String> {
    Ok(format!("up for {} s", STARTED.elapsed().as_secs()).into())
}

/// Sets the word `greet` says. Served on the admin door only.
fn set_greeting(ctx: &Ctx) -> Result<Out, String> {
    let word = ctx.str("word")?.trim().to_owned();
    if word.is_empty() {
        return Err("the greeting must be a word, not empty space".to_owned());
    }

    *greeting() = word.clone();
    // A backend with a Cockpit page would name the greeting in `Mcp::status` and call
    // `changed(mcp::STATUS)` here, after the lock is released. `mcps/demo` shows that.
    Ok(format!("the greeting is now `{word}`").into())
}

// ---- What each door serves ------------------------------------------------------------------------

const EVERYDAY: &[Tool] = &[
    Tool::new(
        "greet",
        "Say hello to somebody.",
        || {
            json!({
                "type": "object",
                "properties": { "name": { "type": "string", "description": "Who to greet." } },
                "required": ["name"],
            })
        },
        greet,
    )
    .titled("Say hello")
    .doing(Hints::READS),
    Tool::new(
        "uptime",
        "How long this daemon has been running, in seconds.",
        || json!({ "type": "object", "additionalProperties": false }),
        uptime,
    )
    .titled("How long it has been up")
    .doing(Hints::READS),
];

const SETTINGS: &[Tool] = &[Tool::new(
    "set_greeting",
    "Change the word `greet` says.",
    || {
        json!({
            "type": "object",
            "properties": {
                "word": { "type": "string", "description": "The new greeting, such as `Hei`." },
            },
            "required": ["word"],
        })
    },
    set_greeting,
)
.titled("Set the greeting")
.doing(Hints::WRITES)];

/// Two doors, and each is its own MCP. The bare one is `mcp-hello.sock`, `admin` is
/// `mcp-hello-admin.sock`. They do not nest: an agent registered against the everyday door cannot call
/// `set_greeting` at all, because that tool is not served there. Register an agent against the door it
/// should have, and register it twice if it should have both.
const DOORS: &[Door] = &[
    Door::new(None, EVERYDAY),
    Door::new(Some("admin"), SETTINGS),
];

struct Hello;

impl Mcp for Hello {
    const NAME: &'static str = "hello";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn doors() -> &'static [Door] {
        DOORS
    }
}

fn main() -> ! {
    // Start the clock here, not at the first call. A lazy static is built when something first reads
    // it, so an untouched `STARTED` would make the first `uptime` answer zero however long the daemon
    // had been up.
    LazyLock::force(&STARTED);
    mcp::run::<Hello>()
}
