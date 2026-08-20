//! Today it greets; tomorrow it is Signal, Telegram and WhatsApp behind one vocabulary instead of
//! three, plus a caption backend. This file is the skeleton that whole thing grows out of.
//!
//! It is also where the four-door shape earns itself. The doors are not permission levels stacked on
//! each other — they are four separate MCPs into one daemon, and an agent registers against the one it
//! should have:
//!
//! | door | what it is |
//! |---|---|
//! | `readonly` | searching and reading the local cached mirror of the chat content |
//! | `live` | the real chat proxies — connecting, sending |
//! | `caption` | running a prompt over many media files, local or by URL |
//! | `admin` | setting the thing up: linking devices, endpoint credentials |
//!
//! The `readonly`/`live` split is the one worth pausing on. *Offline reads are never gated on the
//! network* stops being a rule someone has to remember and becomes structural: an agent on `readonly`
//! cannot invoke a network path, because no tool that touches one is served there.
//!
//! Each placeholder tool proves a single claim about the spine, so they stay until the real tools push
//! them out: `slow` demonstrates concurrency, `fail` shows a failing tool reaching the model as text,
//! and `caption` and `set_endpoint` hold their doors open.

use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use mcp::{Ctx, Door, Mcp, Tool, Value, json};

/// A per-user daemon makes a plain `static` honest state — and `Mutex::new` being `const` means it
/// needs no lazy init, no `OnceLock`, and no dependency.
static GREETING: Mutex<String> = Mutex::new(String::new());
static ENDPOINT: Mutex<String> = Mutex::new(String::new());

fn greeting() -> Result<String, String> {
    let word = GREETING.lock().map_err(|_| "the greeting is poisoned")?;
    Ok(if word.is_empty() {
        "hello".to_owned()
    } else {
        word.clone()
    })
}

fn endpoint() -> String {
    match ENDPOINT.lock() {
        Ok(e) if !e.is_empty() => e.clone(),
        _ => "not configured".to_owned(),
    }
}

fn greet(ctx: &Ctx) -> Result<String, String> {
    let who = ctx.opt_str("who").unwrap_or("world");
    Ok(format!("{} {who}", greeting()?))
}

/// Blocks deliberately. If `tools/list` still answers while this sleeps, requests are concurrent and
/// replies may finish in any order — exactly what this tool exists to show.
///
/// It sits on `live` because that is where the real blocking work will be: a socket to Signal, a
/// message going out. Nothing on `readonly` may ever wait on a network this way.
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

/// A knob a person turns, which is why it lives on `admin` and an agent cannot reach it.
fn set_greeting(ctx: &Ctx) -> Result<String, String> {
    let text = ctx.str("text")?;
    *GREETING.lock().map_err(|_| "the greeting is poisoned")? = text.to_owned();
    mcp::changed(mcp::STATUS);
    Ok(format!("the greeting is now {text:?}"))
}

/// Placeholder for the captioning endpoint's address.
///
/// Note for whoever writes the real one: the **credential** does not belong here. It goes to the
/// keyring via `secret-tool`, is never returned by any method, and is never written into the tree.
/// Only the non-secret address lives in a `static` like this.
fn set_endpoint(ctx: &Ctx) -> Result<String, String> {
    let url = ctx.str("url")?;
    *ENDPOINT.lock().map_err(|_| "the endpoint is poisoned")? = url.to_owned();
    mcp::changed(mcp::STATUS);
    Ok(format!("the captioning endpoint is now {url:?}"))
}

/// Placeholder holding the `caption` door open until the real thing lands.
///
/// The signature is the part worth keeping: media arrives **by path or URL, never base64**. Same uid,
/// same machine — that is what the boundary is for, and a few thousand images through a JSON string
/// would be absurd.
fn caption(ctx: &Ctx) -> Result<String, String> {
    let prompt = ctx.str("prompt")?;
    let media = ctx
        .args
        .get("media")
        .and_then(Value::as_array)
        .ok_or("`media` is required and must be an array of paths or URLs")?;
    Ok(format!(
        "would run {prompt:?} over {} file(s) via {} — not implemented yet",
        media.len(),
        endpoint()
    ))
}

/// Reading the local mirror. Nothing here may ever wait on a network.
const READ: &[Tool] = &[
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
        "fail",
        "Always fails, so you can see what a tool failure looks like.",
        || json!({ "type": "object" }),
        fail,
    ),
];

/// The real proxies: connecting and sending. These are the ones allowed to block on a far end.
const LIVE: &[Tool] = &[Tool::new(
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
)];

const CAPTION: &[Tool] = &[Tool::new(
    "caption",
    "Run a prompt over media files, given as local paths or URLs.",
    || {
        json!({
            "type": "object",
            "properties": {
                "prompt": { "type": "string", "description": "What to ask of each file." },
                "media": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Local paths or URLs. Never file contents."
                }
            },
            "required": ["prompt", "media"]
        })
    },
    caption,
)];

/// The knobs a person turns, which is what makes them the whole of the `admin` door — the page opens
/// it and renders a form for each, with nothing to filter out.
const SETTINGS: &[Tool] = &[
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
    ),
    Tool::new(
        "set_endpoint",
        "Set the captioning endpoint's address.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Where captioning requests go." }
                },
                "required": ["url"]
            })
        },
        set_endpoint,
    ),
];

/// No bare door on purpose: there is no sensible "everything" surface here, so `mcp_shim liebefechten`
/// reaches nothing and you name the door you want.
const DOORS: &[Door] = &[
    Door::new(Some("readonly"), READ),
    Door::new(Some("live"), LIVE),
    Door::new(Some("caption"), CAPTION),
    Door::new(Some("admin"), SETTINGS),
];

struct Liebefechten;

impl Mcp for Liebefechten {
    const NAME: &'static str = "liebefechten";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn doors() -> &'static [Door] {
        DOORS
    }

    fn status() -> Value {
        json!({
            "greeting": greeting().unwrap_or_else(|e| e),
            "endpoint": endpoint(),
        })
    }
}

fn main() -> ! {
    mcp::run::<Liebefechten>()
}
