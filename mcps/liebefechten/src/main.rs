//! Today it greets; tomorrow it is four chat networks, mail, and a caption backend sitting behind one
//! vocabulary instead of four. This file is the skeleton that whole thing grows out of.
//!
//! Each placeholder tool proves a single claim about the spine, so they stay until the real tools push
//! them out: `slow` demonstrates concurrency, `fail` shows a failing tool reaching the model as text,
//! and `set_greeting` proves the admin split.

use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use mcp::{Ctx, Mcp, Tool, Value, json};

/// A per-user daemon makes a plain `static` honest state — and `Mutex::new` being `const` means it
/// needs no lazy init, no `OnceLock`, and no dependency.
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

/// Blocks deliberately. If `tools/list` still answers while this sleeps, requests are concurrent and
/// replies may finish in any order — exactly what this tool exists to show.
fn slow(ctx: &Ctx) -> Result<String, String> {
    let seconds = ctx.i64("seconds")?.clamp(0, 60);
    thread::sleep(Duration::from_secs(seconds as u64));
    Ok(format!(
        "slept {seconds}s. If tools/list answered while this ran, concurrency works."
    ))
}

/// A guaranteed failure, on purpose: the caller must receive a readable `isError` result — never a
/// dead connection, never a JSON-RPC fault.
fn fail(_: &Ctx) -> Result<String, String> {
    Err("this tool always fails, deliberately — you are reading an isError result".to_owned())
}

/// Admin-only: an ordinarily-registered agent can neither list nor invoke it, while a page can.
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
