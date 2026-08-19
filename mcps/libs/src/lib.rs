//! Everything a backend shouldn't have to write: the socket, systemd's passed-in file descriptor, the
//! handshake, version negotiation, per-request concurrency, `tools/list`, resources, subscriptions,
//! and which connections may see admin tools.
//!
//! A backend implements [`Mcp`], declares a `&'static [Tool]`, and calls [`run`] — that is the whole
//! deal. **If a backend ever needs more than a `Tool` literal and a function, this crate is the wrong
//! place for that need, and this crate is what gets fixed.**
//!
//! ```ignore
//! const TOOLS: &[Tool] = &[
//!     Tool::new("join", "Join the party.", || json!({ "type": "object" }), join),
//!     Tool::new("reset", "Empty the list.", || json!({ "type": "object" }), reset).admin(),
//! ];
//!
//! struct Botparty;
//! impl Mcp for Botparty {
//!     const NAME: &'static str = "botparty";
//!     const VERSION: &'static str = env!("CARGO_PKG_VERSION");
//!     fn tools() -> &'static [Tool] { TOOLS }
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

/// The one resource every backend has for free: [`Mcp::status`], rendered as a page would see it.
///
/// Signal a change here with [`changed`] and every subscribed page re-reads on its own. Nobody polls.
pub const STATUS: &str = "mcp://status";

/// The surface a backend declares; the spine supplies every default. The one thing with no default is
/// [`Mcp::tools`].
pub trait Mcp {
    /// Names more than the daemon: it becomes `mcp-<NAME>.sock` and `mcp-<NAME>.service` too.
    const NAME: &'static str;
    /// Convention is `env!("CARGO_PKG_VERSION")`.
    const VERSION: &'static str;

    fn tools() -> &'static [Tool];

    /// Extra resources a page may read and subscribe to. [`STATUS`] always exists — leave it out here.
    fn resources() -> &'static [Resource] {
        &[]
    }

    /// Fields for the status card. Every page refresh reads this, so keep it cheap.
    fn status() -> Value {
        json!({})
    }

    /// Advice for the model, delivered during `initialize`. `None` to stay silent.
    fn instructions() -> Option<&'static str> {
        None
    }
}

/// Per-invocation state for a single [`Tool`] call. Persistent data lives in `static`s; none of it is
/// here.
///
/// The lifetime is there for one payoff: `args` points straight at the request's parsed JSON rather
/// than owning a copy.
pub struct Ctx<'a> {
    /// `params.arguments`, verbatim. `Value::Null` when the request carried none.
    pub args: &'a Value,
    /// True on the admin door. Reach for it only when a tool's *output* is legitimately different
    /// there; if the tool should exist for admins alone, say that in the declaration with
    /// [`Tool::admin`].
    pub admin: bool,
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

/// One thing an agent (or a page) can do.
pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    /// JSON Schema for the arguments, evaluated when the tool is listed. The UI's config form is
    /// generated from it too, so a per-property `description` is written once and shown twice.
    pub schema: fn() -> Value,
    pub call: Call,
    /// When true the tool is hidden from `tools/list` and its calls are refused on agent connections.
    pub admin: bool,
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
            admin: false,
        }
    }

    /// Make this tool admin-only. The flag exists only where it is set, so ordinary tools carry no
    /// mark at all.
    pub const fn admin(self) -> Tool {
        Tool {
            name: self.name,
            description: self.description,
            schema: self.schema,
            call: self.call,
            admin: true,
        }
    }
}

/// Something a page can read and subscribe to.
pub struct Resource {
    /// Conventionally `mcp://<something>`.
    pub uri: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    /// `application/json` unless [`Resource::new`] is told otherwise.
    pub mime: &'static str,
    pub read: fn(&Ctx) -> Result<String, String>,
    /// Same meaning as `Tool::admin`: absent from everyday listings and refused on that door.
    pub admin: bool,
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
            admin: false,
        }
    }

    pub const fn admin(self) -> Resource {
        Resource {
            admin: true,
            ..self
        }
    }
}

/// Serve `T` on its socket until the process dies; the type is `!` because it never returns.
///
/// A startup failure prints to stderr and exits 1 — it never falls back. A daemon that is alive but
/// not listening where `mcp_shim` goes looking is harder to diagnose than one that is plainly down.
pub fn run<T: Mcp>() -> ! {
    sock::serve::<T>()
}
