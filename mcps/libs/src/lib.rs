//! Everything a backend shouldn't have to write: the sockets, systemd's passed-in file descriptors,
//! the handshake, version negotiation, per-request concurrency, and every MCP method.
//!
//! A backend implements [`Mcp`], declares its [`Door`]s, and calls [`run`] - that is the whole deal.
//! **If a backend ever needs more than a literal and a function, this crate is the wrong place for
//! that need, and this crate is what gets fixed.**
//!
//! ```ignore
//! const TOOLS: &[Tool] = &[
//!     Tool::new("greet", "Say hello.", || json!({ "type": "object" }), greet),
//! ];
//!
//! const DOORS: &[Door] = &[Door::new(None, TOOLS)];
//!
//! struct Demo;
//! impl Mcp for Demo {
//!     const NAME: &'static str = "demo";
//!     const VERSION: &'static str = env!("CARGO_PKG_VERSION");
//!     fn doors() -> &'static [Door] { DOORS }
//! }
//!
//! fn main() -> ! { mcp::run::<Demo>() }
//! ```
//!
//! # Two protocols, one API
//!
//! The names here are the ones MCP `2026-07-28` uses, because that is where the protocol is going.
//! The daemon builds two ways and serves one of them: `rpc.rs` speaks `2026-07-28`, `rpc_legacy.rs`
//! speaks the older `initialize` era, and the `modern` feature chooses. **Nothing a backend writes
//! differs between them**, and no backend may read that feature.

mod feature;
// One dispatcher is compiled, never both, and neither ever asks which protocol a request is using:
// the build already decided. `rpc_legacy.rs` says why the older one is still here and when it goes.
#[cfg(feature = "modern")]
mod rpc;
#[cfg(not(feature = "modern"))]
#[path = "rpc_legacy.rs"]
mod rpc;
mod sock;
mod subs;
pub mod testing;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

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

    /// Advice for the model, delivered with the server's identity. `None` to stay silent.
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
/// simply its own MCP: `mcpcat` dials it by name and an agent registers against the one it should
/// have. Which door a connection arrived on is decided by the kernel, recorded nowhere on the wire and
/// never re-confirmed, so there is nothing for a caller to claim or spoof.
pub struct Door {
    pub suffix: Option<&'static str>,
    pub tools: &'static [Tool],
    pub resources: &'static [Resource],
    pub templates: &'static [Template],
    pub prompts: &'static [Prompt],
}

impl Door {
    pub const fn new(suffix: Option<&'static str>, tools: &'static [Tool]) -> Door {
        Door {
            suffix,
            tools,
            resources: &[],
            templates: &[],
            prompts: &[],
        }
    }

    /// Resources this door serves. [`STATUS`] is there anyway - leave it out.
    pub const fn reading(self, resources: &'static [Resource]) -> Door {
        Door { resources, ..self }
    }

    /// Resource templates this door serves: one URI shape standing for many resources.
    pub const fn matching(self, templates: &'static [Template]) -> Door {
        Door { templates, ..self }
    }

    /// Prompts this door offers to the person at the keyboard.
    pub const fn asking(self, prompts: &'static [Prompt]) -> Door {
        Door { prompts, ..self }
    }

    /// `mcp-<name>` or `mcp-<name>-<suffix>`, the stem both the socket and the unit are named from.
    pub(crate) fn stem(&self, name: &str) -> String {
        match self.suffix {
            Some(suffix) => format!("mcp-{name}-{suffix}"),
            None => format!("mcp-{name}"),
        }
    }
}

// ---- what a tool answers with ---------------------------------------------------------------------

/// What a tool hands back when it succeeds.
///
/// Most tools need only `Ok("done".into())`. The other two exist because MCP has a place
/// for them and both clients read it: [`Out::Data`] fills `structuredContent` so a caller gets JSON
/// rather than prose, and [`Out::Link`] points at a resource instead of inlining it - the wire form of
/// the rule that a large blob travels by path, never as base64.
pub enum Out {
    Text(String),
    Data(Value),
    Link {
        uri: String,
        name: String,
        mime: &'static str,
    },
}

impl Out {
    /// Point at a resource rather than carry it.
    pub fn link(uri: impl Into<String>, name: impl Into<String>, mime: &'static str) -> Out {
        Out::Link {
            uri: uri.into(),
            name: name.into(),
            mime,
        }
    }
}

impl From<String> for Out {
    fn from(text: String) -> Out {
        Out::Text(text)
    }
}

impl From<&str> for Out {
    fn from(text: &str) -> Out {
        Out::Text(text.to_owned())
    }
}

impl From<Value> for Out {
    fn from(data: Value) -> Out {
        Out::Data(data)
    }
}

/// A tool's return type. The `Err` branch is not an error in the JSON-RPC sense: it is delivered as a
/// normal result whose `isError` flag is true, so the model can read the message and choose another
/// move. Turn it into a transport-level failure instead and that choice is taken from it.
pub type Call = fn(&Ctx) -> Result<Out, String>;

/// What a resource or a template read hands back: the text of it.
pub type Read = fn(&Ctx) -> Result<String, String>;

/// Suggestions for an argument somebody is part way through typing.
pub type Suggest = fn(&Ctx, &str) -> Vec<String>;

// ---- the things a door serves ---------------------------------------------------------------------

/// One thing an agent (or a page) can do. Which agents can do it is settled by the [`Door`] it is
/// declared on, so there is no flag here to say so.
pub struct Tool {
    pub name: &'static str,
    /// A label for a person to read. Set it with [`Tool::titled`]. `name` stays the identifier.
    pub title: Option<&'static str>,
    pub description: &'static str,
    /// JSON Schema for the arguments, evaluated when the tool is listed. The UI's config form is
    /// generated from it too, so a per-property `description` is written once and shown twice.
    pub schema: fn() -> Value,
    /// JSON Schema for [`Out::Data`], when the tool returns structured output. Set it with
    /// [`Tool::returning`]. A tool that declares one **must** answer with data that fits it.
    pub output: Option<fn() -> Value>,
    /// What the tool does to the world, for a client deciding whether to ask a person first.
    pub hints: Hints,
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
            title: None,
            description,
            schema,
            output: None,
            hints: Hints::NONE,
            call,
        }
    }

    /// A label for a person, shown by a client that lists tools for someone to pick from. It never
    /// changes what the tool is called: a caller still says `greet`, not "Greet Somebody".
    pub const fn titled(self, title: &'static str) -> Tool {
        Tool {
            title: Some(title),
            ..self
        }
    }

    /// The shape of this tool's [`Out::Data`].
    pub const fn returning(self, output: fn() -> Value) -> Tool {
        Tool {
            output: Some(output),
            ..self
        }
    }

    /// What the tool does to the world. See [`Hints`].
    pub const fn doing(self, hints: Hints) -> Tool {
        Tool { hints, ..self }
    }
}

/// What a tool does to the world, so a client can decide whether to ask a person first.
///
/// These are hints and never a boundary: they travel in the tool list, which is the server's own word
/// for itself. A client is told to treat them as untrusted. Sort tools by what they do to the world
/// anyway - a door whose tools cannot reach a network is a stronger statement than any flag.
pub struct Hints {
    /// The tool only reads. Nothing it does changes anything.
    pub read_only: bool,
    /// The tool may remove or overwrite something. Only meaningful when `read_only` is false.
    pub destructive: bool,
    /// Calling it twice with the same arguments does the same as calling it once.
    pub idempotent: bool,
    /// It touches something outside this machine.
    pub open_world: bool,
}

impl Hints {
    /// Says nothing. A client then assumes the careful defaults: not read-only, destructive, and open
    /// to the world.
    pub const NONE: Hints = Hints {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    };

    /// Reads and changes nothing, and stays on this machine.
    pub const READS: Hints = Hints {
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    };

    /// Changes something here, but removes nothing and reaches no network.
    pub const WRITES: Hints = Hints {
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    };

    /// Removes or overwrites something here.
    pub const DESTROYS: Hints = Hints {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: false,
    };

    /// The same as `self`, but it reaches off this machine.
    pub const fn networked(self) -> Hints {
        Hints {
            open_world: true,
            ..self
        }
    }
}

/// Something a page or an agent can read, and a page can subscribe to, on whichever [`Door`]s list it.
pub struct Resource {
    /// Conventionally `mcp://<something>`.
    pub uri: &'static str,
    pub name: &'static str,
    /// A label for a person to read. Set it with [`Resource::titled`].
    pub title: Option<&'static str>,
    pub description: &'static str,
    /// `application/json` from [`Resource::new`]; anything else is a struct literal away.
    pub mime: &'static str,
    pub read: Read,
}

impl Resource {
    pub const fn new(
        uri: &'static str,
        name: &'static str,
        description: &'static str,
        read: Read,
    ) -> Resource {
        Resource {
            uri,
            name,
            title: None,
            description,
            mime: "application/json",
            read,
        }
    }

    /// A label for a person. `name` stays the identifier.
    pub const fn titled(self, title: &'static str) -> Resource {
        Resource {
            title: Some(title),
            ..self
        }
    }
}

/// One URI shape standing for many resources, such as `mcp://note/{id}`.
///
/// A client fills in the braces and reads the result. The variables arrive in [`Ctx::args`] as an
/// object, so a template read uses `ctx.str("id")` exactly as a tool reads an argument.
pub struct Template {
    /// The shape, with each variable in braces: `mcp://note/{id}`.
    pub uri: &'static str,
    pub name: &'static str,
    pub title: Option<&'static str>,
    pub description: &'static str,
    pub mime: &'static str,
    pub read: Read,
    /// Suggestions while somebody types a variable. It is given the variable's name in
    /// [`Ctx::args`] alongside anything already filled in, and the part typed so far.
    pub suggest: Option<Suggest>,
}

impl Template {
    pub const fn new(
        uri: &'static str,
        name: &'static str,
        description: &'static str,
        read: Read,
    ) -> Template {
        Template {
            uri,
            name,
            title: None,
            description,
            mime: "application/json",
            read,
            suggest: None,
        }
    }

    pub const fn titled(self, title: &'static str) -> Template {
        Template {
            title: Some(title),
            ..self
        }
    }

    /// Offer suggestions while somebody types one of the variables.
    pub const fn suggesting(self, suggest: Suggest) -> Template {
        Template {
            suggest: Some(suggest),
            ..self
        }
    }
}

/// A message a prompt is made of.
pub struct Msg {
    pub role: &'static str,
    pub text: String,
}

impl Msg {
    /// Words put in the person's mouth. Nearly every prompt is one of these.
    pub fn user(text: impl Into<String>) -> Msg {
        Msg {
            role: "user",
            text: text.into(),
        }
    }

    /// Words put in the model's mouth, to set up an exchange.
    pub fn assistant(text: impl Into<String>) -> Msg {
        Msg {
            role: "assistant",
            text: text.into(),
        }
    }
}

/// One argument a [`Prompt`] takes.
pub struct Arg {
    pub name: &'static str,
    pub title: Option<&'static str>,
    pub description: &'static str,
    pub required: bool,
}

impl Arg {
    pub const fn new(name: &'static str, description: &'static str) -> Arg {
        Arg {
            name,
            title: None,
            description,
            required: false,
        }
    }

    /// The prompt cannot be built without it.
    pub const fn required(self) -> Arg {
        Arg {
            required: true,
            ..self
        }
    }

    pub const fn titled(self, title: &'static str) -> Arg {
        Arg {
            title: Some(title),
            ..self
        }
    }
}

/// A message template **a person** picks, as against a [`Tool`], which the model calls.
///
/// A client shows it as a slash command. The arguments arrive in [`Ctx::args`], so a prompt reads them
/// the way a tool reads its own.
pub struct Prompt {
    pub name: &'static str,
    pub title: Option<&'static str>,
    pub description: &'static str,
    pub arguments: &'static [Arg],
    pub render: fn(&Ctx) -> Result<Vec<Msg>, String>,
    /// Suggestions while somebody types an argument.
    pub suggest: Option<Suggest>,
}

impl Prompt {
    pub const fn new(
        name: &'static str,
        description: &'static str,
        arguments: &'static [Arg],
        render: fn(&Ctx) -> Result<Vec<Msg>, String>,
    ) -> Prompt {
        Prompt {
            name,
            title: None,
            description,
            arguments,
            render,
            suggest: None,
        }
    }

    pub const fn titled(self, title: &'static str) -> Prompt {
        Prompt {
            title: Some(title),
            ..self
        }
    }

    /// Offer suggestions while somebody types one of the arguments.
    pub const fn suggesting(self, suggest: Suggest) -> Prompt {
        Prompt {
            suggest: Some(suggest),
            ..self
        }
    }
}

// ---- what a call can do while it runs --------------------------------------------------------------

/// How serious a log record is. The list and the order are syslog's, which MCP adopts.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Debug,
    Info,
    Notice,
    Warning,
    Error,
    Critical,
    Alert,
    Emergency,
}

impl Level {
    pub(crate) const fn wire(self) -> &'static str {
        match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Notice => "notice",
            Level::Warning => "warning",
            Level::Error => "error",
            Level::Critical => "critical",
            Level::Alert => "alert",
            Level::Emergency => "emergency",
        }
    }

    pub(crate) fn parse(name: &str) -> Option<Level> {
        Some(match name {
            "debug" => Level::Debug,
            "info" => Level::Info,
            "notice" => Level::Notice,
            "warning" => Level::Warning,
            "error" => Level::Error,
            "critical" => Level::Critical,
            "alert" => Level::Alert,
            "emergency" => Level::Emergency,
            _ => return None,
        })
    }
}

/// The channel back to the caller while a request is still running.
///
/// It is `pub(crate)` on purpose: a backend reaches it only through [`Ctx`], so the two protocols can
/// fill it differently without any backend noticing.
pub(crate) struct Wire {
    pub tx: Sender<Vec<u8>>,
    /// Present when the caller asked to be told about progress, and equal to what it asked with.
    pub progress: Option<Value>,
    /// The lowest level the caller wants to hear about, if it wants to hear anything.
    pub logging: Option<Level>,
    /// Set the moment the caller gives up, or its connection goes.
    pub cancelled: Arc<AtomicBool>,
}

/// Per-invocation state for a single call. Persistent data lives in `static`s; none of it is here.
///
/// The lifetime is there for one payoff: `args` points straight at the request's parsed JSON rather
/// than owning a copy.
///
/// There is deliberately nothing here naming the door. A tool that would behave differently on two
/// doors is two tools, declared on the door each belongs to - which is the whole point of declaring
/// doors, and it beats a branch inside one tool that nothing can see from the outside.
pub struct Ctx<'a> {
    /// The arguments, verbatim. `Value::Null` when the request carried none.
    ///
    /// A tool gets `params.arguments`, a prompt gets its own arguments, and a template read gets the
    /// variables pulled out of the URI. One field, because they are the same thing to the code that
    /// reads them.
    pub args: &'a Value,
    pub(crate) wire: &'a Wire,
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

    /// True once the caller has given up, or its connection has gone.
    ///
    /// A call that runs for a long time should check this between steps and return early. A cheap one
    /// never needs to. Nothing interrupts a thread: the daemon can only tell you, and it is up to the
    /// tool to stop.
    pub fn cancelled(&self) -> bool {
        self.wire.cancelled.load(Ordering::Relaxed)
    }

    /// Report how far along this call is.
    ///
    /// `done` must grow with each report. `total` is the end, when it is known. Nothing is sent unless
    /// the caller asked to be told, so a tool may call this freely.
    pub fn progress(&self, done: f64, total: Option<f64>, message: &str) {
        let Some(token) = &self.wire.progress else {
            return;
        };
        let mut params = json!({ "progressToken": token, "progress": done, "message": message });
        if let Some(total) = total {
            params["total"] = json!(total);
        }
        self.notify("notifications/progress", params);
    }

    /// Tell the caller something while the call is still running.
    ///
    /// The daemon's own stderr goes to the journal, which the agent that called never sees, so this is
    /// the only way to say something to the caller mid-call. Nothing is sent unless the caller asked
    /// for records at this level or below.
    pub fn log(&self, level: Level, message: &str) {
        let wanted = self.wire.logging.is_some_and(|lowest| level >= lowest);
        if !wanted {
            return;
        }
        self.notify(
            "notifications/message",
            json!({ "level": level.wire(), "data": message }),
        );
    }

    fn notify(&self, method: &str, params: Value) {
        let mut line = json!({ "jsonrpc": "2.0", "method": method, "params": params })
            .to_string()
            .into_bytes();
        line.push(b'\n');
        let _ = self.wire.tx.send(line);
    }
}

/// Serve `T` on its doors until the process dies; the type is `!` because it never returns.
///
/// A startup failure prints to stderr and exits - it never falls back. A daemon that is alive but not
/// listening where `mcpcat` goes looking is harder to diagnose than one that is plainly down.
pub fn run<T: Mcp>() -> ! {
    sock::serve::<T>()
}
