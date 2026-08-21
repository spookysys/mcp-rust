//! A backend with tools and doors and nothing else: three tools over two doors.
//!
//! Most MCP servers serve tools and no other feature, so this is the common case. `mcps/demo` shows one
//! example of every feature the lib serves and is longer; copy whichever is closer to what you are
//! building.
//!
//! There is no resource, template, prompt, `status` field, or instructions here. Each of those has a
//! default in the lib, so a backend that does not want one writes nothing. The `mcp://status` resource
//! is still served, because every door gets it.

use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use mcp::{Ctx, Door, Hints, Mcp, Out, Tool, json};

/// The moment the daemon started, which every `uptime` call measures from.
static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);

/// The word `greet` says. `set_greeting` on the admin door changes it; `greet` on the bare door reads
/// it. Both doors are the same daemon, so a change made on one shows up on the other.
static GREETING: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new("Hello".to_owned()));

fn greeting() -> std::sync::MutexGuard<'static, String> {
    GREETING.lock().expect("the greeting lock is poisoned")
}

// ---- tools ----------------------------------------------------------------------------------------

/// Greet someone by name.
fn greet(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("name")?;
    Ok(format!("{}, {name}!", greeting()).into())
}

/// How long the daemon has been running, in seconds.
fn uptime(_: &Ctx) -> Result<Out, String> {
    Ok(format!("up for {} s", STARTED.elapsed().as_secs()).into())
}

/// Set the word `greet` says. Served on the admin door only.
fn set_greeting(ctx: &Ctx) -> Result<Out, String> {
    let word = ctx.str("word")?.trim().to_owned();
    if word.is_empty() {
        return Err("the greeting must be a word, not empty space".to_owned());
    }

    *greeting() = word.clone();
    // A backend with a Cockpit page would name the greeting in `Mcp::status` and call
    // `changed(mcp::STATUS)` here, once the lock is released. `mcps/demo` shows that.
    Ok(format!("the greeting is now `{word}`").into())
}

// ---- what each door serves ------------------------------------------------------------------------

const MAIN_TOOLS: &[Tool] = &[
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

const ADMIN_TOOLS: &[Tool] = &[Tool::new(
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

// Two doors, so two sockets: `mcp-hello.sock` and `mcp-hello-admin.sock`. The bare one serves `greet`
// and `uptime`; the admin one serves `set_greeting`. An agent on the bare socket has no `set_greeting`
// in its list and cannot call it. An agent that needs both registers against both.
const DOORS: &[Door] = &[
    Door::new(None, MAIN_TOOLS),
    Door::new(Some("admin"), ADMIN_TOOLS)
        .described("hello MCP - the admin door, where a person sets the greeting"),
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
    // Force the clock now, not at the first call. A `LazyLock` is built when something first reads it,
    // so an untouched `STARTED` would make the first `uptime` report zero, however long the daemon had
    // been up.
    LazyLock::force(&STARTED);
    mcp::run::<Hello>()
}
