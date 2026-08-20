//! Everything a backend shouldn't have to write: the sockets, systemd's passed-in file descriptors,
//! the handshake, version negotiation, per-request concurrency, `tools/list`, resources,
//! subscriptions, and which door serves what.
//!
//! A backend implements [`Mcp`], declares its [`Door`]s, and calls [`run`] — that is the whole deal.
//! **If a backend ever needs more than a `Tool` literal and a function, this crate is the wrong place
//! for that need, and this crate is what gets fixed.**
//!
//! ```ignore
//! const EVERYDAY: &[Tool] = &[
//!     Tool::new("join", "Join the party.", || json!({ "type": "object" }), join),
//! ];
//! const SETTINGS: &[Tool] = &[
//!     Tool::new("reset", "Empty the list.", || json!({ "type": "object" }), reset),
//! ];
//!
//! const DOORS: &[Door] = &[
//!     Door::new(None, EVERYDAY),
//!     Door::new(Some("admin"), SETTINGS),
//! ];
//!
//! struct Botparty;
//! impl Mcp for Botparty {
//!     const NAME: &'static str = "botparty";
//!     const VERSION: &'static str = env!("CARGO_PKG_VERSION");
//!     fn doors() -> &'static [Door] { DOORS }
//! }
//!
//! fn main() -> ! { mcp::run::<Botparty>() }
//! ```

mod rpc;
mod sock;
mod subs;
pub mod testing;

pub use serde_json;
pub use serde_json::{Value, json};
pub use subs::changed;

/// The one resource every door has for free: [`Mcp::status`], rendered as a page would see it.
///
/// Signal a change here with [`changed`] and every subscribed page re-reads on its own. Nobody polls.
pub const STATUS: &str = "mcp://status";

/// The surface a backend declares; the spine supplies every default. The one thing with no default is
/// [`Mcp::doors`].
pub trait Mcp {
    /// Names more than the daemon: it becomes `mcp-<NAME>.service` and the stem of every socket.
    const NAME: &'static str;
    /// Convention is `env!("CARGO_PKG_VERSION")`.
    const VERSION: &'static str;

    /// Every socket this backend listens on, and what each one serves.
    fn doors() -> &'static [Door];

    /// Fields for the status card. Every page refresh reads this, so keep it cheap.
    fn status() -> Value {
        json!({})
    }

    /// Advice for the model, delivered during `initialize`. `None` to stay silent.
    fn instructions() -> Option<&'static str> {
        None
    }
}

/// One socket into the daemon, and everything served on it.
///
/// The suffix names the socket: `None` is the bare `mcp-<name>.sock`, `Some("admin")` is
/// `mcp-<name>-admin.sock`. A backend need not have a bare door at all.
///
/// **Nothing in this crate knows what "admin" means.** A door named `admin` is a convention among the
/// people who write backends and the page that opens it, not a mode the lib implements. Each door is
/// simply its own MCP: `mcp_shim` dials it by name and an agent registers against the one it should
/// have. Which door a connection arrived on is decided by the kernel, recorded nowhere on the wire and
/// never re-confirmed, so there is nothing for a caller to claim or spoof.
pub struct Door {
    pub suffix: Option<&'static str>,
    pub tools: &'static [Tool],
    pub resources: &'static [Resource],
}

impl Door {
    pub const fn new(suffix: Option<&'static str>, tools: &'static [Tool]) -> Door {
        Door {
            suffix,
            tools,
            resources: &[],
        }
    }

    /// Resources this door serves. [`STATUS`] is there anyway — leave it out.
    pub const fn reading(self, resources: &'static [Resource]) -> Door {
        Door { resources, ..self }
    }

    /// `mcp-<name>` or `mcp-<name>-<suffix>`, the stem both the socket and the unit are named from.
    pub(crate) fn stem(&self, name: &str) -> String {
        match self.suffix {
            Some(suffix) => format!("mcp-{name}-{suffix}"),
            None => format!("mcp-{name}"),
        }
    }
}

/// Per-invocation state for a single [`Tool`] call. Persistent data lives in `static`s; none of it is
/// here.
///
/// The lifetime is there for one payoff: `args` points straight at the request's parsed JSON rather
/// than owning a copy.
///
/// There is deliberately nothing here naming the door. A tool that would behave differently on two
/// doors is two tools, declared on the door each belongs to — which is the whole point of declaring
/// doors, and it beats a branch inside one tool that nothing can see from the outside.
pub struct Ctx<'a> {
    /// `params.arguments`, verbatim. `Value::Null` when the request carried none.
    pub args: &'a Value,
}

impl Ctx<'_> {
    /// Read a required string argument; the error message names the missing key. Most tools open with
    /// this.
    pub fn str(&self, key: &str) -> Result<&str, String> {
        self.args
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("`{key}` is required and must be a string"))
    }

    /// A present-but-optional string argument.
    pub fn opt_str(&self, key: &str) -> Option<&str> {
        self.args.get(key).and_then(Value::as_str)
    }

    /// Read a required integer argument, or fail with the key named.
    pub fn i64(&self, key: &str) -> Result<i64, String> {
        self.args
            .get(key)
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("`{key}` is required and must be a whole number"))
    }
}

/// A tool's return type. The `Err` branch is not an error in the JSON-RPC sense: it is delivered as a
/// normal result whose `isError` flag is true, so the model can read the message and choose another
/// move. Turn it into a transport-level failure instead and that choice is taken from it.
pub type Call = fn(&Ctx) -> Result<String, String>;

/// One thing an agent (or a page) can do. Which agents can do it is settled by the [`Door`] it is
/// declared on, so there is no flag here to say so.
pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    /// JSON Schema for the arguments, evaluated when the tool is listed. The UI's config form is
    /// generated from it too, so a per-property `description` is written once and shown twice.
    pub schema: fn() -> Value,
    pub call: Call,
}

impl Tool {
    pub const fn new(
        name: &'static str,
        description: &'static str,
        schema: fn() -> Value,
        call: Call,
    ) -> Tool {
        Tool {
            name,
            description,
            schema,
            call,
        }
    }
}

/// Something a page can read and subscribe to, on whichever [`Door`]s list it.
pub struct Resource {
    /// Conventionally `mcp://<something>`.
    pub uri: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    /// `application/json` from [`Resource::new`]; anything else is a struct literal away.
    pub mime: &'static str,
    pub read: fn(&Ctx) -> Result<String, String>,
}

impl Resource {
    pub const fn new(
        uri: &'static str,
        name: &'static str,
        description: &'static str,
        read: fn(&Ctx) -> Result<String, String>,
    ) -> Resource {
        Resource {
            uri,
            name,
            description,
            mime: "application/json",
            read,
        }
    }
}

/// Serve `T` on its doors until the process dies; the type is `!` because it never returns.
///
/// A startup failure prints to stderr and exits — it never falls back. A daemon that is alive but not
/// listening where `mcp_shim` goes looking is harder to diagnose than one that is plainly down.
pub fn run<T: Mcp>() -> ! {
    sock::serve::<T>()
}
