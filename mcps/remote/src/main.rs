//! Remote MCP servers behind this machine's doors.
//!
//! A remote MCP server is usually one address, and the client that wants to use it is one that can
//! speak only stdio. This daemon is the bridge: one door per remote server, each forwarding every
//! message to that server and writing back what it says. The client meets the far server's tools and
//! its protocol era; nothing between them changes a message.
//!
//! The list of servers is a setting, not a `const`, and that is the one way this backend differs from
//! its neighbours. A remote server's address belongs to the person, not to this repository, and it
//! must not be published with the code. So `const DOORS` becomes a list built from the settings file
//! at start: one door named after each server, and the admin door that changes the list.
//!
//! ```text
//! agent  --> ncat -U --> mcp-remote-example.sock        --> the remote server
//! person --> the Cockpit page --> mcp-remote-admin.sock --> the settings and the keyring
//! ```
//!
//! A socket unit is written at install time, so a server added to the settings does not get one until
//! `cargo xtask install remote` runs again. Until then the admin door reports it, because that is
//! where the person is looking, and no door answers for it.
//!
//! Two secrets belong to each server and both are in the keyring: the OAuth token, and the header set,
//! which often carries a token of its own. The settings carry the address, the transport, and whether
//! a header set exists. Nothing returns either secret.

mod config;
mod oauth;
mod remote;
mod tools;

use std::sync::OnceLock;

use mcp::{Door, Hints, Mcp, Tool, Value, json};

/// The rule the tools that remove something carry, after their own description.
///
/// It goes in the description because that is what a client puts in front of the model on every
/// `tools/list`. The model meets the rule at each listing rather than once when it connected, so a
/// long conversation cannot drift away from it. The admin door says it again in `instructing`.
///
/// One yes, not the two that `mcps/imap` asks for before it sends. Nothing here reaches another
/// person: this backend changes what this machine connects to, and it sends no message to anybody.
macro_rules! ask_first {
    ($what:literal) => {
        concat!(
            $what,
            "\n\nDo not call this until the person has said yes to this exact action. Tell them what \
             it changes and how much of it, then wait for a clear yes. \"ok\" or no objection is not \
             a yes. If they say no, do not rephrase it and ask again."
        )
    };
}

/// The admin door: reads first, then the writes, then the two that remove. A door is sorted by what
/// each tool does to the world.
const ADMIN_TOOLS: &[Tool] = &[
    Tool::new(
        "list_servers",
        "Every remote server this daemon is set up with, the door each one has, and whether a token \
         is held for it. Start here. A server whose `door` is reported has a socket only after \
         `cargo xtask install remote` has written it.",
        || json!({ "type": "object", "additionalProperties": false }),
        tools::list_servers,
    )
    .titled("List the servers")
    .doing(Hints::READS),
    Tool::new(
        "test_server",
        "Ask one server whether it answers at its address. This is a GET with no body, and the answer \
         says whether it is reachable and whether it wants a sign-in. A server that takes only POST \
         answers 405 here, and that is normal.",
        name_schema,
        tools::test_server,
    )
    .titled("Test a server")
    .doing(Hints::READS.networked()),
    Tool::new(
        "add_server",
        "Add one remote MCP server, with the transport to reach it by and any headers it needs. The \
         tool does not connect to it and does not sign in. Its door is written by the next \
         `cargo xtask install remote`, because a socket unit belongs to systemd and not to this \
         daemon.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "A short name for the server, in lowercase letters, digits, \
                                        `-`, and `_`. It names the door and the keyring account, so \
                                        it cannot be changed without adding the server again.",
                    },
                    "url": {
                        "type": "string",
                        "description": "The server's address. https except on loopback, because a \
                                        token over plain HTTP would travel in the clear.",
                    },
                    "transport": {
                        "type": "string",
                        "enum": ["auto", "http", "sse"],
                        "description": "`auto` tries Streamable HTTP and falls back to the older SSE \
                                        pair when the server answers 404 or 405 to a POST. That is \
                                        what mcp-remote calls http-first.",
                    },
                    "headers": tools::headers_schema(),
                },
                "required": ["name", "url"],
            })
        },
        tools::add_server,
    )
    .titled("Add a server")
    .doing(Hints::WRITES),
    Tool::new(
        "set_headers",
        "Replace one server's header set, or clear it. Use this for a server that wants a fixed header \
         instead of, or as well as, OAuth. The headers are kept in the keyring and nothing reads them \
         back out.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "The server's name, as `list_servers` shows it.",
                    },
                    "headers": tools::headers_schema(),
                },
                "required": ["name"],
            })
        },
        tools::set_headers,
    )
    .titled("Set the headers")
    .doing(Hints::WRITES),
    Tool::new(
        "authorize",
        "Sign in to one server with OAuth, and keep the token in the keyring. This opens the person's \
         browser and waits for the answer on a loopback port, so it needs somebody at the machine. \
         A message to a server that needs a sign-in starts the same sign-in by itself, so this is for \
         signing in ahead of time, or again after `sign_out`.",
        name_schema,
        tools::authorize,
    )
    .titled("Sign in")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "sign_out",
        ask_first!(
            "Forget the OAuth token for one server. The registration stays, so signing in again asks \
             for less. Nothing on the server changes, and no other server is touched."
        ),
        name_schema,
        tools::sign_out,
    )
    .titled("Sign out")
    .doing(Hints::DESTROYS)
    .confirming(),
    Tool::new(
        "remove_server",
        ask_first!(
            "Remove one server from the settings and clear its token, registration, and header set. \
             The remote server itself is untouched. Its socket unit stays until the next \
             `cargo xtask install remote`, which removes it, and the secrets cannot be recovered from \
             here afterwards."
        ),
        name_schema,
        tools::remove_server,
    )
    .titled("Remove a server")
    .doing(Hints::DESTROYS)
    .confirming(),
];

/// The one argument the tools that address a configured server take.
fn name_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "description": "The server's name, as `list_servers` shows it." },
        },
        "required": ["name"],
    })
}

/// The doors, built once from the settings and kept for the life of the process.
///
/// A door's suffix and description are `&'static str`, so each server's name is leaked once here. The
/// list cannot change while the daemon runs: a socket unit that does not exist cannot be served, and
/// the settings file is read at start for exactly that reason.
static DOORS: OnceLock<Vec<Door>> = OnceLock::new();

fn doors() -> &'static [Door] {
    DOORS.get_or_init(|| {
        let mut doors = vec![
            Door::new(Some("admin"), ADMIN_TOOLS)
                .described("remote MCP - the admin door, where a person adds servers and signs in")
                .instructing(
                    "The settings for this daemon's remote MCP servers. Each server becomes a door of \
                     its own, named `mcp-remote-<name>.sock`, and that door forwards every message to \
                     the server untouched: the tools met there are the server's own, in its protocol \
                     era. Use `list_servers` to see what is set up and whether a token is held, \
                     `add_server` to add one, and `test_server` to prove its address answers. \
                     `authorize` opens a browser and waits for the sign-in to come back, so it needs \
                     the person at the machine. A message to a server that answers 401 starts the \
                     same sign-in by itself. A server added here \
                     gets its socket from the next `cargo xtask install remote`, not from this daemon. \
                     No tool here returns a token or a header value, and the status card says only \
                     whether they exist. Every tool that removes something needs the person to say yes \
                     to that exact action first: name what you are about to remove, and wait. If the \
                     person says no to a call, do not rephrase it and ask again; ask them what they \
                     want instead. Do not reach this daemon by any other route, such as a script on \
                     its socket: that is the same act without the person's yes.",
                ),
        ];
        // A settings file that does not parse is reported by `status` and by `main`, which refuses to
        // start. Here that leaves the admin door alone, because a daemon that cannot read its list
        // still has to be reachable to say what is wrong.
        if let Ok(setup) = config::setup() {
            for server in setup.servers {
                let name: &'static str = Box::leak(server.name.into_boxed_str());
                let described: &'static str =
                    Box::leak(format!("remote MCP - the door to `{name}`").into_boxed_str());
                doors.push(Door::piping(Some(name), remote::connect).described(described));
            }
        }
        doors
    })
}

struct RemoteMcp;

impl Mcp for RemoteMcp {
    const NAME: &'static str = "remote";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn doors() -> &'static [Door] {
        doors()
    }

    /// Settings only, and never a request to a remote server.
    ///
    /// A page reads this on every load and subscribes to it. A status that connected would make an
    /// unreachable server into a page that hangs, so the only thing looked up is whether a token is
    /// held, and the keyring's own answer when it cannot be asked.
    fn status() -> Value {
        let setup = match config::setup() {
            Ok(setup) => setup,
            Err(e) => return json!({ "error": e }),
        };
        let mut servers = Vec::with_capacity(setup.servers.len());
        for server in &setup.servers {
            let mut entry = json!({
                "name": server.name,
                "url": server.url,
                "transport": server.transport.name(),
                "headers": server.headers,
            });
            match oauth::present(&server.name) {
                Ok(signed_in) => entry["signed_in"] = json!(signed_in),
                Err(why) => entry["keyring"] = json!(why),
            }
            servers.push(entry);
        }
        json!({ "servers": servers })
    }
}

fn main() -> ! {
    // The settings are read before anything listens. A file that exists and does not parse is not an
    // empty setup: starting with one would serve a daemon that quietly lost every server the person
    // added, and the admin door would look as if it had never been used.
    if let Err(e) = config::setup() {
        eprintln!("remote: {e}");
        std::process::exit(2);
    }
    mcp::run::<RemoteMcp>()
}
