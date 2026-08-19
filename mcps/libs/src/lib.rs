//! The spine every backend in `mcps/` is built on.
//!
//! A backend implements [`Mcp`], declares a `&'static [Tool]`, and calls [`run`]. Everything else — the
//! socket, systemd's passed-in file descriptor, the MCP handshake, version negotiation, concurrency,
//! `tools/list`, resources, subscriptions, and whether this connection may see the admin tools — lives
//! here. **If writing a backend ever needs more than a `Tool` literal and a function, this crate is
//! wrong and this crate gets fixed.**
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

/// The resource every backend has without asking: whatever [`Mcp::status`] returns.
///
/// Call [`changed`] with it when something a status card would show has moved, and any subscribed page
/// re-reads it. Nothing polls.
pub const STATUS: &str = "mcp://status";

/// What a backend must provide. Only [`Mcp::tools`] has no default.
pub trait Mcp {
    /// Also the socket name (`mcp-<NAME>.sock`) and the unit name (`mcp-<NAME>.service`).
    const NAME: &'static str;
    /// Conventionally `env!("CARGO_PKG_VERSION")`.
    const VERSION: &'static str;

    fn tools() -> &'static [Tool];

    /// Data a page can read and subscribe to. [`STATUS`] is always present and is not listed here.
    fn resources() -> &'static [Resource] {
        &[]
    }

    /// The status card's fields. Keep it cheap: it is read on every page refresh.
    fn status() -> Value {
        json!({})
    }

    /// Guidance handed to a model at `initialize`, if this backend needs any.
    fn instructions() -> Option<&'static str> {
        None
    }
}

/// Everything one *call* needs to know. Global state lives in `static`s; this is per-invocation.
///
/// The lifetime exists only so `args` borrows the request's already-parsed JSON instead of cloning it.
pub struct Ctx<'a> {
    /// `params.arguments`, exactly as the caller sent them. `Value::Null` when there were none.
    pub args: &'a Value,
    /// Whether this connection asked for the admin surface. A tool whose *output* legitimately differs
    /// may read this; a tool that should only exist for admins says so with [`Tool::admin`] instead.
    pub admin: bool,
}

impl Ctx<'_> {
    /// A string argument, or `Err` naming it — the shape almost every tool starts with.
    pub fn str(&self, key: &str) -> Result<&str, String> {
        self.args
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("`{key}` is required and must be a string"))
    }

    /// An optional string argument.
    pub fn opt_str(&self, key: &str) -> Option<&str> {
        self.args.get(key).and_then(Value::as_str)
    }

    /// An integer argument, or `Err` naming it.
    pub fn i64(&self, key: &str) -> Result<i64, String> {
        self.args
            .get(key)
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("`{key}` is required and must be a whole number"))
    }
}

/// What a tool returns: text for the model, or an error *for the model to read*.
///
/// An `Err` becomes a result carrying `isError`, never a JSON-RPC error — the model is meant to see what
/// went wrong and try something else, which a transport-level failure would hide from it.
pub type Call = fn(&Ctx) -> Result<String, String>;

/// One thing an agent (or a page) can do.
pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    /// The JSON Schema for the arguments. Also what generates the config form in the UI, so a
    /// `description` on each property earns its keep twice.
    pub schema: fn() -> Value,
    pub call: Call,
    /// Admin-only: absent from `tools/list` on an agent connection, and refused there.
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

    /// Mark this tool admin-only. Written only where it is true, so the everyday case stays quiet.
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
    pub mime: &'static str,
    pub read: fn(&Ctx) -> Result<String, String>,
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

/// Serve this backend on its socket, forever. Never returns.
///
/// Fails loudly to stderr and exits 1 rather than falling back to anything: a daemon that is up but not
/// listening where its shim expects is worse than a daemon that is down.
pub fn run<T: Mcp>() -> ! {
    sock::serve::<T>()
}
