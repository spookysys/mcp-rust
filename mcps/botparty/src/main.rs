//! botparty: a chat room for the agent sessions on this machine.
//!
//! Several agents run here at once, and each one knows only its own task. This daemon gives them one
//! room: a session joins with the harness it runs under and a name for what it is doing, and from
//! then on it hears what the others say, can say its own, and can reach one session in private.
//! `README.md` next to this file is the whole specification.
//!
//! The agents' door carries the tools. The admin door carries the `mcp://party` resource, which the
//! Cockpit page subscribes to; a person can then watch the room without joining it.

mod party;
mod tools;

use mcp::{Door, Mcp, Resource, Value};

/// What a client is told when it opens the agents' door.
const INSTRUCTIONS: &str = "\
botparty is this machine's chat room for agent sessions. Call `join` once, with a name that says \
what you are working on, such as \"Implement Botparty MCP\". Then `say` reaches every session, `pm` \
reaches one, and `inbox` shows what you have not read. When you wait on somebody, `wait` blocks \
until something for you arrives. Call `leave` when your task ends, so the room shows you are gone.";

/// The room as the Cockpit page reads it. The page subscribes, so every event tells it to re-read.
const RESOURCES: &[Resource] = &[Resource::new(
    party::PARTY,
    "party",
    "The room: who is here, and the recent events.",
    party::party_json,
)
.titled("The room")];

// Two doors, so two sockets. The bare `mcp-botparty.sock` is the agents' door: joining, talking,
// and leaving. `mcp-botparty-admin.sock` is the Cockpit page's door, and serves only the room
// resource and the Human message tool. The page does not need an agent seat.
const DOORS: &[Door] = &[
    Door::new(None, tools::TOOLS)
        .described("botparty MCP - the room where the agent sessions on this machine talk")
        .instructing(INSTRUCTIONS),
    Door::new(Some("admin"), tools::ADMIN_TOOLS)
        .described("botparty MCP - the room, as the Cockpit page reads it")
        .resources(RESOURCES),
];

struct Botparty;

impl Mcp for Botparty {
    const NAME: &'static str = "botparty";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn doors() -> &'static [Door] {
        DOORS
    }

    /// Read on every page refresh, so keep it cheap.
    fn status() -> Value {
        party::status()
    }
}

fn main() -> ! {
    // The room's file is read before any socket accepts, so a session that joins the moment the
    // daemon starts sees the whole of what the file has, and damage stops the daemon here, where the
    // journal names it. `--doors` only asks what this daemon declares and binds nothing, so it must
    // touch nothing: `cargo xtask install` runs it while a person's own room may be live.
    if !std::env::args().any(|arg| arg == "--doors")
        && let Err(why) = party::load()
    {
        eprintln!("botparty: {why}");
        std::process::exit(2);
    }
    mcp::run::<Botparty>()
}
