//! Nothing yet but a greeting — this is the skeleton the real thing grows into: the four chat networks,
//! mail, and the caption backend behind one vocabulary rather than four.
//!
//! Its tools exist to prove one property of the spine each, so keep them until the real ones replace
//! them: `slow` proves concurrency, `fail` proves that a failing tool reaches the model as text, and
//! `set_greeting` proves the admin split.

use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use mcp::{Ctx, Mcp, Tool, Value, json};

/// One daemon per user, so shared state is honestly a `static`. `Mutex::new` is const, so this needs no
/// initialiser, no `OnceLock` and no dependency.
static GREETING: Mutex<String> = Mutex::new(String::new());

fn greeting() -> Result<String, String> {
    let word = GREETING.lock().map_err(|_| "the greeting is poisoned")?;
    Ok(if word.is_empty() {
        "hello".to_owned()
    } else {
        word.clone()
    })
}

fn greet(ctx: &Ctx) -> Result<String, String> {
    let who = ctx.opt_str("who").unwrap_or("world");
    Ok(format!("{} {who}", greeting()?))
}

/// Sleeps, so that `tools/list` answering instantly while this runs *is* the proof that requests are
/// handled concurrently and that replies may come back in any order.
fn slow(ctx: &Ctx) -> Result<String, String> {
    let seconds = ctx.i64("seconds")?.clamp(0, 60);
    thread::sleep(Duration::from_secs(seconds as u64));
    Ok(format!(
        "slept {seconds}s. If tools/list answered while this ran, concurrency works."
    ))
}

/// Always fails, on purpose: the caller should see a readable result carrying `isError`, not a dead
/// transport and not a JSON-RPC error.
fn fail(_: &Ctx) -> Result<String, String> {
    Err("this tool always fails, deliberately — you are reading an isError result".to_owned())
}

/// Admin-only, so an agent registered the ordinary way cannot see it or call it, and a page can.
fn set_greeting(ctx: &Ctx) -> Result<String, String> {
    let text = ctx.str("text")?;
    *GREETING.lock().map_err(|_| "the greeting is poisoned")? = text.to_owned();
    mcp::changed(mcp::STATUS);
    Ok(format!("the greeting is now {text:?}"))
}

const TOOLS: &[Tool] = &[
    Tool::new(
        "greet",
        "Say hello to someone.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "who": { "type": "string", "description": "Who to greet. Defaults to the world." }
                }
            })
        },
        greet,
    ),
    Tool::new(
        "slow",
        "Sleep for a while, to show that other calls are not blocked meanwhile.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "seconds": { "type": "integer", "description": "How long to sleep, 0-60." }
                },
                "required": ["seconds"]
            })
        },
        slow,
    ),
    Tool::new(
        "fail",
        "Always fails, so you can see what a tool failure looks like.",
        || json!({ "type": "object" }),
        fail,
    ),
    Tool::new(
        "set_greeting",
        "Change the word used to greet people.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "The new greeting word." }
                },
                "required": ["text"]
            })
        },
        set_greeting,
    )
    .admin(),
];

struct Liebefechten;

impl Mcp for Liebefechten {
    const NAME: &'static str = "liebefechten";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn tools() -> &'static [Tool] {
        TOOLS
    }

    fn status() -> Value {
        json!({ "greeting": greeting().unwrap_or_else(|e| e) })
    }
}

fn main() -> ! {
    mcp::run::<Liebefechten>()
}
