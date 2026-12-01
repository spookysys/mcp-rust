//! The library every backend links against. It turns a declaration into a running MCP daemon.
//!
//! A backend describes what it serves - doors, and the tools, resources, templates, and prompts on
//! each - as `const` data and a few functions. This crate does the rest: it binds the sockets, takes
//! the file descriptors systemd passes in, answers the handshake, negotiates the version, runs each
//! request, and implements every MCP method. A backend writes a literal and a function, never a line
//! of protocol. If it ever needs more than that, the gap is here, and this is the crate we fix.
//!
//! ```text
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
//! # What a daemon needs from this machine
//!
//! A backend is more than its protocol. It has to find the directory its settings belong in, write a
//! file without leaving half of one behind, and read a password it must never hand back. Those are
//! [`xdg`], [`store`] and [`secret`], and they are here because every daemon needs them, whether or
//! not it ever opens a socket to somebody else's machine. `net` is the crate for that other case, and
//! a backend that talks to nobody does not depend on it.
//!
//! None of the three costs a dependency. `store` uses the `serde_json` already here, and the other two
//! use only `std` and the `secret-tool` command the desktop ships.
//!
//! # Connection presence
//!
//! A door can use [`Door::presence`] to follow identified connections. The callbacks receive a [`Peer`]
//! and the client identity. The library checks heartbeats and reports disconnects outside the registry lock.
//! Other doors have no heartbeat thread. Connection identity does not establish a conversation identity.
//!
//! # Two protocols, one API
//!
//! The daemon is built for one of two MCP protocols and serves that one. The types and methods here
//! use the names from the newer protocol, `2026-07-28`, because that is where MCP is going. `rpc.rs`
//! speaks it; `rpc_legacy.rs` speaks the older `initialize` era; the `modern` feature picks the build.
//! A backend reads none of this and writes the same source either way.

mod feature;
// Exactly one dispatcher is compiled. The `modern` feature picks it, and neither dispatcher ever
// checks the protocol at runtime, because the build has already settled it. `rpc_legacy.rs` records
// why the older one still exists and when it can be deleted.
#[cfg(feature = "modern")]
mod rpc;
#[cfg(not(feature = "modern"))]
#[path = "rpc_legacy.rs"]
mod rpc;
pub mod secret;
mod sock;
pub mod store;
mod subs;
pub mod testing;
pub mod xdg;

use std::borrow::Cow;
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};

pub use serde_json;
pub use serde_json::{Value, json};
pub use subs::{changed, relist};

/// The status resource, served on every door without the backend declaring it.
///
/// Reading it returns the backend's [`Mcp::status`] fields plus three the lib fills in: `name`,
/// `version`, and the number of open connections. A page subscribes to this URI; when a tool changes
/// something the status card shows, it calls [`changed`] with this URI and the page re-reads. Nothing
/// is on a timer.
pub const STATUS: &str = "mcp://status";

/// What a backend declares.
///
/// `NAME`, `VERSION`, and [`doors`](Mcp::doors) have no default and must be given. `status` and
/// `instructions` do have defaults, so a backend that needs neither leaves them out.
pub trait Mcp {
    /// The daemon's name, and the stem of every socket and unit: `mcp-<NAME>.sock`,
    /// `mcp-<NAME>-<door>.sock`, and `mcp-<NAME>.service`.
    const NAME: &'static str;
    /// Reported to clients as the server version. Use `env!("CARGO_PKG_VERSION")`.
    const VERSION: &'static str;

    /// Every socket this backend listens on, and what each one serves.
    fn doors() -> &'static [Door];

    /// Extra fields to merge into the [`STATUS`] resource. Every page refresh reads this, so keep it
    /// cheap. The default is empty, which still yields the name, version, and connection count.
    fn status() -> Value {
        json!({})
    }

    /// A note handed to the model with the server's identity, if the backend wants to say how to be
    /// used. The default, `None`, sends nothing, and the lib omits the field rather than sending null.
    ///
    /// This is what every door says unless it says otherwise. A door with its own
    /// [`Door::instructing`] uses that instead, which is what a backend whose doors serve different
    /// work wants: see `mcps/examples/demo`.
    fn instructions() -> Option<&'static str> {
        None
    }
}

/// One socket, and everything served on it. Each door is a separate MCP.
///
/// The suffix is the socket name: `None` is the bare `mcp-<name>.sock`, and `Some("admin")` is
/// `mcp-<name>-admin.sock`. A backend can declare any set of doors, with or without a bare one.
///
/// A connection may call only what its door lists. Nothing filters by who is calling, because the door
/// a connection arrived on already decides what it may call, and the kernel fixed the door when it
/// accepted the socket. No door here is privileged over another. That a door named `admin` tends to
/// hold the settings tools is a habit of the backends and the Cockpit page; this crate never reads the
/// name.
/// A list a door serves: fixed for the life of the process, or asked for when somebody wants it.
///
/// Almost every list is `Fixed`. It is a `const` slice, it is served straight from the binary, and it
/// costs no allocation. `Asked` is for a list that depends on something a person can change - a feature
/// they have switched off, an account they have added - and the function is called on each request, so
/// what a caller sees is what is true now.
///
/// The lib announces the change: after every `tools/call` it asks each `Asked` list again and sends
/// `list_changed` for the ones that moved. A backend never has to remember to say so. See
/// [`relist`] for the rare change that happens outside a tool call.
pub enum Serves<T: 'static> {
    Fixed(&'static [T]),
    Asked(fn() -> Vec<T>),
}

impl<T: Clone + 'static> Serves<T> {
    /// What this list holds right now. Borrowed for a `Fixed` list, so the common case allocates
    /// nothing.
    pub(crate) fn now(&self) -> Cow<'static, [T]> {
        match self {
            Serves::Fixed(items) => Cow::Borrowed(items),
            Serves::Asked(build) => Cow::Owned(build()),
        }
    }
}

impl<T: 'static> Serves<T> {
    /// Whether this list is asked for rather than fixed. It decides two things: whether the door
    /// advertises `listChanged`, and whether [`relist`] watches it.
    pub(crate) const fn is_asked(&self) -> bool {
        matches!(self, Serves::Asked(_))
    }
}

/// Optional connection callbacks. The library calls them outside its registry lock.
/// `opened` runs once after client identification. `closed` runs when input closes or a heartbeat fails.
pub struct Presence {
    pub opened: fn(Peer, &Value) -> Result<(), String>,
    pub closed: fn(Peer),
    /// Time between heartbeat requests. Quiet clients stay connected while they answer.
    pub interval: std::time::Duration,
    /// Maximum time to wait for each heartbeat reply.
    pub timeout: std::time::Duration,
}

/// A door's instructions: a fixed text, or a function the lib calls each time a client connects.
pub enum Says {
    Fixed(&'static str),
    Asked(fn() -> String),
}

pub struct Door {
    pub suffix: Option<&'static str>,
    /// What this door is for, in one line a person reads. `cargo xtask install` writes it into the
    /// door's `.socket` unit as `Description=`. The default says only which door it is, so set this
    /// when the door has a purpose worth naming.
    pub description: Option<&'static str>,
    /// What a client connecting here is told about this door, handed to the model with the server's
    /// identity. `None` falls back to [`Mcp::instructions`].
    ///
    /// This is not [`Door::description`], which goes to systemd for a person reading `systemctl`.
    /// This one goes on the wire, for the model, and it is per door because every other thing a door
    /// offers is: a door serving four settings tools should not be told to start by listing folders it
    /// does not have.
    ///
    /// [`Door::instructing`] sets a fixed text, and [`Door::asking_instructions`] sets a function.
    pub instructions: Option<Says>,
    pub tools: Serves<Tool>,
    pub resources: Serves<Resource>,
    /// Templates have no `Serves`, because the protocol has no `templates/list_changed`: a template
    /// list that could change would have no way to say so.
    pub templates: &'static [Template],
    pub prompts: Serves<Prompt>,
    pub presence: Option<Presence>,
    /// Whether this door can deliver Claude Code channel events.
    pub channel: bool,
}

impl Door {
    pub const fn new(suffix: Option<&'static str>, tools: &'static [Tool]) -> Door {
        Door {
            suffix,
            description: None,
            instructions: None,
            tools: Serves::Fixed(tools),
            resources: Serves::Fixed(&[]),
            templates: &[],
            prompts: Serves::Fixed(&[]),
            presence: None,
            channel: false,
        }
    }

    /// Offer Claude Code channel events. Native channel approval remains the client's responsibility.
    pub const fn channel(self) -> Door {
        Door {
            channel: true,
            ..self
        }
    }

    /// Follow identified connections and check that their clients still respond.
    pub const fn presence(self, presence: Presence) -> Door {
        Door {
            presence: Some(presence),
            ..self
        }
    }

    /// A door whose tools are asked for on each request, rather than fixed.
    ///
    /// For a backend that serves a group of tools only when somebody wants them. `mcps/caldav` does
    /// this: a person who keeps their tasks elsewhere turns the task tools off, and they leave the
    /// list rather than sitting in it to be ignored.
    pub const fn asking(suffix: Option<&'static str>, tools: fn() -> Vec<Tool>) -> Door {
        Door {
            tools: Serves::Asked(tools),
            ..Door::new(suffix, &[])
        }
    }

    /// Say what this door is for. The line reaches `systemctl` as the socket unit's `Description=`.
    pub const fn described(self, description: &'static str) -> Door {
        Door {
            description: Some(description),
            ..self
        }
    }

    /// Say what this door is for, to the model rather than to systemd. It replaces
    /// [`Mcp::instructions`] on this door and leaves the other doors with it.
    pub const fn instructing(self, instructions: &'static str) -> Door {
        Door {
            instructions: Some(Says::Fixed(instructions)),
            ..self
        }
    }

    /// Ask for this door's instructions each time a client connects, rather than fixing them.
    ///
    /// For a door whose text depends on a setting. `mcps/imap` does this: the sentence that tells
    /// the model to get a yes before it sends is there only while the person's switch asks for one.
    /// A client reads the instructions once, when it connects, so a change reaches the next
    /// connection and not the open ones.
    pub const fn asking_instructions(self, instructions: fn() -> String) -> Door {
        Door {
            instructions: Some(Says::Asked(instructions)),
            ..self
        }
    }

    /// Add resources to this door. [`STATUS`] is served without adding it, so leave it out.
    pub const fn resources(self, resources: &'static [Resource]) -> Door {
        Door {
            resources: Serves::Fixed(resources),
            ..self
        }
    }

    /// Ask for this door's resources on each request, rather than fixing them.
    pub const fn asking_resources(self, resources: fn() -> Vec<Resource>) -> Door {
        Door {
            resources: Serves::Asked(resources),
            ..self
        }
    }

    /// Add resource templates: URI shapes such as `mcp://note/{id}` that stand for many resources.
    pub const fn templates(self, templates: &'static [Template]) -> Door {
        Door { templates, ..self }
    }

    /// Add prompts, the slash commands a person picks.
    pub const fn prompts(self, prompts: &'static [Prompt]) -> Door {
        Door {
            prompts: Serves::Fixed(prompts),
            ..self
        }
    }

    /// Ask for this door's prompts on each request, rather than fixing them.
    pub const fn asking_prompts(self, prompts: fn() -> Vec<Prompt>) -> Door {
        Door {
            prompts: Serves::Asked(prompts),
            ..self
        }
    }

    /// What a client that connects to this door is told now: the door's own text, or `fallback`,
    /// which is [`Mcp::instructions`], when the door has none.
    pub(crate) fn instructs(&self, fallback: Option<&'static str>) -> Option<String> {
        match self.instructions {
            Some(Says::Fixed(text)) => Some(text.to_owned()),
            Some(Says::Asked(ask)) => Some(ask()),
            None => fallback.map(str::to_owned),
        }
    }

    /// What `Description=` says for this door's unit: the backend's own line, or one naming the door.
    pub(crate) fn describes(&self, name: &str) -> String {
        let text = match self.description {
            Some(text) => text.to_owned(),
            None => format!("{name} MCP - the {} door", self.suffix.unwrap_or("main")),
        };
        // One door is reported on one line, with tabs between the fields, and `Description=` is one line
        // too. A tab or a newline in a backend's own text would break both, so they fold into spaces
        // here rather than truncating the line or splicing a directive into the generated unit.
        text.replace(['\t', '\n', '\r'], " ")
    }

    /// The name the socket and the unit share: `mcp-<name>`, or `mcp-<name>-<suffix>` for a named door.
    pub(crate) fn stem(&self, name: &str) -> String {
        match self.suffix {
            Some(suffix) => format!("mcp-{name}-{suffix}"),
            None => format!("mcp-{name}"),
        }
    }
}

// ---- what a tool answers with ---------------------------------------------------------------------

/// What a tool returns when it succeeds.
///
/// `Text` is the common case: a line for the model to read. `Data` carries JSON that fits the tool's
/// output schema, and the lib sends it twice - as `structuredContent` and as a text rendering - so a
/// client that reads either one gets the answer. `Link` returns a reference to a resource instead of
/// its bytes, which is how a large payload stays out of the reply: the caller reads the URI only when
/// it wants the content.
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
    /// Return a reference to a resource, rather than its content.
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

/// The function behind a tool: it reads arguments from [`Ctx`] and returns an answer or an error.
///
/// The `Err` string is not a JSON-RPC error. The lib delivers it as an ordinary result with `isError`
/// set, so the model reads the message and tries another move. A panic inside the tool is caught and
/// delivered the same way, so one broken tool fails its own call and the daemon keeps running.
pub type CallFn = fn(&Ctx) -> Result<Out, String>;

/// The function behind a resource or a template read. It returns the text of the resource.
pub type ReadFn = fn(&Ctx) -> Result<String, String>;

/// The function behind completion. It is given the [`Ctx`] and the text typed so far, and returns the
/// candidates that match.
pub type SuggestFn = fn(&Ctx, &str) -> Vec<String>;

// ---- the things a door serves ---------------------------------------------------------------------

/// One tool a door offers. What may call it is settled by which door lists it, not by any field here.
#[derive(Clone)]
pub struct Tool {
    pub name: &'static str,
    /// A label a person reads in a tool picker. Set it with [`Tool::titled`]. `name` stays the
    /// identifier a caller uses.
    pub title: Option<&'static str>,
    pub description: &'static str,
    /// A paragraph the lib adds after `description` when it lists the tool, set with
    /// [`Tool::consenting`]. It holds the backend's rule about asking the person first. It is a
    /// field of its own so that a backend can remove it from a copy of the tool: a door that asks
    /// for its tools on each request sets it to `None` where the person's settings want no question.
    pub consent: Option<&'static str>,
    /// JSON Schema for the arguments, evaluated when the tool is listed. A client reads it to learn how
    /// to call the tool, and the Cockpit page builds its form from the same schema, so each argument is
    /// described once.
    pub schema: fn() -> Value,
    /// JSON Schema for [`Out::Data`], set with [`Tool::returning`]. Declare it only when the tool
    /// returns structured data, and then the data it returns must fit it.
    pub output: Option<fn() -> Value>,
    /// What the tool does to the world, as advice to a client. See [`Hints`].
    pub hints: Hints,
    /// Which tools this one sits with on the Cockpit page, set with [`Tool::grouped`]. Sent in the
    /// tool's `_meta`, where a client is free to ignore it, and the page makes one card per group.
    pub group: Option<&'static str>,
    /// Whether every call must be put to the person by the client, set with [`Tool::confirming`].
    /// Sent as `anthropic/requiresUserInteraction` in the tool's `_meta`. Claude Code then prompts on
    /// every call, in every mode, with no way to allowlist past it; other clients ignore it today.
    pub confirm: bool,
    pub call: CallFn,
}

impl Tool {
    pub const fn new(
        name: &'static str,
        description: &'static str,
        schema: fn() -> Value,
        call: CallFn,
    ) -> Tool {
        Tool {
            name,
            title: None,
            description,
            consent: None,
            schema,
            output: None,
            hints: Hints::NONE,
            group: None,
            confirm: false,
            call,
        }
    }

    /// Add the backend's rule about asking the person first. A client sees it as the last paragraph
    /// of the description. The wording is the backend's own, because only the backend knows what
    /// the action costs.
    pub const fn consenting(self, consent: &'static str) -> Tool {
        Tool {
            consent: Some(consent),
            ..self
        }
    }

    /// The description a client is served: `description`, then `consent` as a paragraph of its own.
    pub(crate) fn describes(&self) -> String {
        match self.consent {
            Some(consent) => format!("{}\n\n{consent}", self.description),
            None => self.description.to_owned(),
        }
    }

    /// Make the client put every call of this tool to the person first, where the client supports
    /// that. For the tools whose consent rule says each action needs its own yes: a send, a delete.
    /// The descriptions still carry the rule in words, for the clients that do not.
    pub const fn confirming(self) -> Tool {
        Tool {
            confirm: true,
            ..self
        }
    }

    /// Put this tool with others on the Cockpit page, under a heading. A tool named for a kind of
    /// record the status lists, such as `test_account`, already has a place on that record's panel
    /// and needs no group; this is for the rest, so the spam lists sit apart from the sweeps.
    pub const fn grouped(self, group: &'static str) -> Tool {
        Tool {
            group: Some(group),
            ..self
        }
    }

    /// Set a human label. It changes nothing about how the tool is called: a caller still says
    /// `greet`, not "Greet Somebody".
    pub const fn titled(self, title: &'static str) -> Tool {
        Tool {
            title: Some(title),
            ..self
        }
    }

    /// Declare the shape of the [`Out::Data`] this tool returns.
    pub const fn returning(self, output: fn() -> Value) -> Tool {
        Tool {
            output: Some(output),
            ..self
        }
    }

    /// Declare what the tool does to the world. See [`Hints`].
    pub const fn doing(self, hints: Hints) -> Tool {
        Tool { hints, ..self }
    }
}

/// What a tool does to the world, so a client can decide whether to confirm with a person first.
///
/// These are advice, not a guard. They ride in the tool list, which is the server describing itself,
/// and a client is told not to trust them. The real guard is the door: put the tools that reach a
/// network behind their own door, and an agent on another door cannot call them, hint or no hint.
#[derive(Clone, Copy)]
pub struct Hints {
    /// The tool changes nothing.
    pub read_only: bool,
    /// The tool can delete or overwrite. Read only when `read_only` is false.
    pub destructive: bool,
    /// Calling it again with the same arguments has the same effect as calling it once.
    pub idempotent: bool,
    /// The tool reaches something off this machine.
    pub open_world: bool,
}

impl Hints {
    /// No hints. A client then assumes the cautious reading: the tool writes, can destroy, is not
    /// idempotent, and reaches the network. Those are the MCP defaults for a tool with no annotations.
    pub const NONE: Hints = Hints {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    };

    /// Reads only, and touches nothing off this machine.
    pub const READS: Hints = Hints {
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    };

    /// Changes something here, deletes nothing, and reaches no network.
    pub const WRITES: Hints = Hints {
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    };

    /// Deletes or overwrites something here.
    pub const DESTROYS: Hints = Hints {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: false,
    };

    /// The same hints, but the tool also reaches off this machine.
    pub const fn networked(self) -> Hints {
        Hints {
            open_world: true,
            ..self
        }
    }
}

/// Something a door serves for reading, which a page can also subscribe to. It appears on whichever
/// [`Door`]s list it.
#[derive(Clone, Copy)]
pub struct Resource {
    /// Conventionally `mcp://<something>`.
    pub uri: &'static str,
    pub name: &'static str,
    /// A label a person reads. Set it with [`Resource::titled`]; the identifier stays `name`.
    pub title: Option<&'static str>,
    pub description: &'static str,
    /// `application/json` from [`Resource::new`]. Set another type in a struct literal when a resource
    /// is not JSON.
    pub mime: &'static str,
    pub read: ReadFn,
}

impl Resource {
    pub const fn new(
        uri: &'static str,
        name: &'static str,
        description: &'static str,
        read: ReadFn,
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

    /// Set a human label. The identifier stays `name`.
    pub const fn titled(self, title: &'static str) -> Resource {
        Resource {
            title: Some(title),
            ..self
        }
    }
}

/// One URI shape that stands for many resources, such as `mcp://note/{id}`.
///
/// A client fills in the braces and reads the result. The lib matches the concrete URI, pulls the
/// variables out, and hands them to `read` in [`Ctx::args`], so a template read uses `ctx.str("id")`
/// exactly as a tool reads an argument. A variable spans one path segment and never a `/`, so
/// `mcp://note/{id}` matches `mcp://note/7` but not `mcp://note/7/extra`.
pub struct Template {
    /// The shape, with each variable in braces: `mcp://note/{id}`.
    pub uri: &'static str,
    pub name: &'static str,
    pub title: Option<&'static str>,
    pub description: &'static str,
    pub mime: &'static str,
    pub read: ReadFn,
    /// Completions while a variable is typed, set with [`Template::suggesting`]. It gets the other
    /// variables in [`Ctx::args`] and the text typed so far.
    pub suggest: Option<SuggestFn>,
}

impl Template {
    pub const fn new(
        uri: &'static str,
        name: &'static str,
        description: &'static str,
        read: ReadFn,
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

    /// Offer completions while one of the variables is typed.
    pub const fn suggesting(self, suggest: SuggestFn) -> Template {
        Template {
            suggest: Some(suggest),
            ..self
        }
    }
}

/// One message in a [`Prompt`].
pub struct Msg {
    pub role: &'static str,
    pub text: String,
}

impl Msg {
    /// A message spoken as the person. Almost every prompt message is one of these.
    pub fn user(text: impl Into<String>) -> Msg {
        Msg {
            role: "user",
            text: text.into(),
        }
    }

    /// A message spoken as the model, to seed the exchange.
    pub fn assistant(text: impl Into<String>) -> Msg {
        Msg {
            role: "assistant",
            text: text.into(),
        }
    }
}

/// One argument a [`Prompt`] accepts.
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

    /// The prompt is refused if this argument is missing, before its render function runs.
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

/// A message template a person picks, where a [`Tool`] is what the model calls. A client shows it as a
/// slash command.
///
/// The arguments arrive in [`Ctx::args`], read the same way a tool reads its own. A required argument
/// that is missing is refused before `render` runs: a prompt is built for a person, and there is no
/// model waiting to read an error result and recover.
#[derive(Clone)]
pub struct Prompt {
    pub name: &'static str,
    pub title: Option<&'static str>,
    pub description: &'static str,
    pub arguments: &'static [Arg],
    pub render: fn(&Ctx) -> Result<Vec<Msg>, String>,
    /// Completions while an argument is typed.
    pub suggest: Option<SuggestFn>,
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

    /// Offer completions while one of the arguments is typed.
    pub const fn suggesting(self, suggest: SuggestFn) -> Prompt {
        Prompt {
            suggest: Some(suggest),
            ..self
        }
    }
}

// ---- what a call can do while it runs --------------------------------------------------------------

/// The severity of a log record. The names and their order are syslog's, which MCP reuses.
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

/// The backend's channel to the caller during a call: progress, log records, and the cancel flag.
///
/// It is `pub(crate)`, reached only through [`Ctx`]. The two protocol builds fill it differently - the
/// newer one reads the log level from each request, the older one from a level set once with
/// `logging/setLevel` - and because a backend never touches `Wire`, that difference never reaches it.
pub(crate) struct Wire {
    pub tx: Sender<Vec<u8>>,
    /// The connection this call arrived on, so a backend can name it again later. See [`Peer`].
    pub conn: u64,
    /// The token the caller sent to ask for progress, echoed on each progress note. `None` if the
    /// caller did not ask.
    pub progress: Option<Value>,
    /// The least severe level the caller wants to hear, or `None` if it wants no log records.
    pub logging: Option<Level>,
    /// Set when the caller cancels this request. A running tool watches it and stops.
    pub cancelled: Arc<AtomicBool>,
}

/// The per-call handle every tool, resource, template, and prompt is given. It holds the parsed
/// arguments and the channel back to the caller. Lasting state lives in the backend's own `static`s,
/// never here.
///
/// The lifetime lets `args` borrow the request's parsed JSON instead of copying it. There is
/// deliberately no door here: a tool that would act differently on two doors is two tools, one on each
/// door, which is clearer than a branch inside one tool that no caller can see.
pub struct Ctx<'a> {
    /// The arguments, as parsed JSON. `Value::Null` when the request carried none.
    ///
    /// A tool gets `params.arguments`, a prompt gets its own arguments, and a template read gets the
    /// variables pulled from the URI. One field, because the code that reads them treats all three the
    /// same.
    pub args: &'a Value,
    pub(crate) wire: &'a Wire,
}

impl Ctx<'_> {
    /// Read a required string argument, or return an error naming the missing key. Most tools open with
    /// this.
    pub fn str(&self, key: &str) -> Result<&str, String> {
        self.args
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("`{key}` is required and must be a string"))
    }

    /// Read an optional string argument.
    pub fn opt_str(&self, key: &str) -> Option<&str> {
        self.args.get(key).and_then(Value::as_str)
    }

    /// Read a required integer argument, or return an error naming the missing key.
    pub fn i64(&self, key: &str) -> Result<i64, String> {
        self.args
            .get(key)
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("`{key}` is required and must be a whole number"))
    }

    /// A handle to the connection this call arrived on, for speaking to it after this call is over.
    ///
    /// A backend that keeps something per caller - a seat in a chat, a watch, a long job - stores this
    /// in its own state. Holding it keeps nothing open; when the peer goes away, [`Peer::alive`] says
    /// so.
    pub fn peer(&self) -> Peer {
        Peer {
            conn: self.wire.conn,
        }
    }

    /// True once the caller has cancelled this request with `notifications/cancelled`.
    ///
    /// A long-running tool should check this between steps and return early. Nothing forces a thread to
    /// stop: the daemon only sets the flag, and the tool decides when to honour it. A cheap tool can
    /// ignore it.
    ///
    /// A caller that simply goes away does not set this. The daemon cannot tell a peer that has left
    /// from one that has finished sending and is waiting for the answer, so it treats neither as a
    /// cancellation, and the tool runs to completion writing into a channel nobody reads. A tool whose
    /// work is expensive enough for that to matter should be cancelled explicitly.
    pub fn cancelled(&self) -> bool {
        self.wire.cancelled.load(Ordering::Relaxed)
    }

    /// Report how far along this call is. `done` should climb with each report, and `total` is the end
    /// when it is known. Nothing is sent unless the caller asked for progress, so a tool can call this
    /// freely.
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

    /// Send a log record to the caller while the call is still running.
    ///
    /// It is sent only if the caller asked for records this severe or worse. The daemon's own stderr
    /// goes to the journal, which the calling agent never sees, so this is the one way a running tool
    /// can say something to the agent that called it.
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
        // Once a request is cancelled the daemon says nothing more under it, and that includes a progress
        // report and a parting log record. The check belongs here, not in each tool: `progress` and `log`
        // are the only ways a running call reaches its caller, and both arrive on this line. A tool that
        // keeps working after a cancel - it may not check `cancelled` between every step - therefore
        // cannot speak by accident.
        if self.wire.cancelled.load(Ordering::Relaxed) {
            return;
        }
        let _ = self.wire.tx.send(subs::notification(method, params));
    }
}

// ---- speaking to a caller after its call ----------------------------------------------------------

/// A handle to the connection one call arrived on, for speaking to it later.
///
/// A backend gets one from [`Ctx::peer`] and stores it with whatever belongs to that caller. It is
/// small and `Copy`, and it holds no channel: it does not keep the connection open, and a connection
/// that has gone is simply no longer found.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Peer {
    /// The registry id of the connection this handle names.
    conn: u64,
}

impl Peer {
    /// The local process which opened the socket, when the operating system supplies it.
    /// A relay's process ID identifies the relay, not its parent session.
    pub fn process_id(&self) -> Option<u32> {
        subs::process_id(self.conn)
    }

    /// Send a Claude Code channel event on a door which declares that capability.
    /// Success means the connection accepted the notification, not that the model read it.
    pub fn channel(
        &self,
        content: &str,
        meta: &std::collections::BTreeMap<String, String>,
    ) -> bool {
        if !subs::channel(self.conn) {
            return false;
        }
        subs::notify_to(
            self.conn,
            subs::notification(
                "notifications/claude/channel",
                json!({"content": content, "meta": meta}),
            ),
        )
    }

    /// Send this connection a log record, if it listens at this level or worse.
    ///
    /// This is [`Ctx::log`] for a call that has already ended. A client that shows log records shows
    /// this one just the same. The level is the one the connection last asked for, so a connection
    /// that never asked for records gets none, and nothing arrives that nobody wanted.
    ///
    /// The answer says whether the connection was still there: `false` is how a backend notices that
    /// a caller has gone. A record a level filtered out still answers `true`.
    pub fn log(&self, level: Level, message: &str) -> bool {
        if !subs::level(self.conn).is_some_and(|lowest| level >= lowest) {
            return subs::alive(self.conn);
        }
        subs::notify_to(
            self.conn,
            subs::notification(
                "notifications/message",
                json!({ "level": level.wire(), "data": message }),
            ),
        )
    }

    /// Whether the connection is still there.
    ///
    /// `false` is proof it has gone. `true` is only what the registry knew at that moment, so treat it
    /// as good news and not as a promise.
    pub fn alive(&self) -> bool {
        subs::alive(self.conn)
    }
}

// ---- a backend's own state ------------------------------------------------------------------------

/// Take a lock on a backend's state, and stop the daemon if a panic has poisoned it.
///
/// Use it wherever a backend reaches its own `static`, in place of `lock().unwrap()`:
///
/// ```
/// # use std::sync::{Mutex, MutexGuard};
/// static NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());
///
/// fn notes() -> MutexGuard<'static, Vec<String>> {
///     mcp::lock(&NOTES, "the notebook")
/// }
/// ```
///
/// A poisoned lock means a tool panicked while holding this state, so what is behind it may be
/// half-written. Rust says so once and there is no way to earn the trust back, so the daemon stops
/// rather than serve from it. That is the same answer the connection registry gives, and for the same
/// reason; there is one policy here, not one per lock.
///
/// It is the opposite of a tool that panics touching nothing shared. That is one caller's logic error,
/// it is caught, and it comes back as a failed call. Most tool bugs are that kind.
///
/// `name` is what the journal will call this lock, so write it as a person would say it: "the notebook",
/// not "NOTES".
///
/// The abort happens at the next lock rather than at the panic, because only a backend knows its own
/// locks. So the caller whose tool panicked gets an ordinary failed call, and the caller after it brings
/// the daemon down. One call late, still loud.
pub fn lock<T>(mutex: &'static Mutex<T>, name: &str) -> MutexGuard<'static, T> {
    mutex.lock().unwrap_or_else(|_| poisoned(name))
}

/// What a poisoned lock does, wherever it is found. It never returns.
///
/// [`lock`] is the usual way in. A backend whose mutex is not a `static`, such as one slot per account,
/// calls this from its own `unwrap_or_else`, so the rule holds there too.
pub fn poisoned(name: &str) -> ! {
    eprintln!(
        "mcp: a thread panicked while holding {name}, so its contents can no longer be trusted. \
         Stopping. The sockets belong to systemd, so they outlive this process and every client \
         reconnects. If this repeats five times in ten seconds systemd stops trying, which is what we \
         want: a restart cannot fix a bug, and a loop would only hide it. The unit sets \
         RUST_BACKTRACE=1, so the panic's backtrace is above this line in the journal."
    );
    // abort, not exit: this is the one failure worth a core dump, and no cleanup should run on state the
    // language has just called untrustworthy.
    process::abort()
}

/// Serve `T` on its doors until the process ends. The return type is `!` because it never returns.
///
/// If startup fails - a door with no unit, a socket another daemon already holds - it prints the reason
/// and exits. It never limps on half-listening, which is harder to notice than a daemon that is plainly
/// down.
pub fn run<T: Mcp>() -> ! {
    sock::serve::<T>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;

    /// What the kernel reports for a process that called `abort`.
    const SIGABRT: i32 = 6;

    static GUARDED: Mutex<u8> = Mutex::new(0);

    /// The ordinary path: nothing has panicked, so the guard comes back and the value is reachable.
    #[test]
    fn an_untouched_lock_hands_over_its_guard() {
        static FINE: Mutex<u8> = Mutex::new(7);
        assert_eq!(*lock(&FINE, "the test lock"), 7);
    }

    /// A poisoned lock stops the daemon, which is the requirement this whole policy rests on.
    ///
    /// The abort would take the test runner with it, so the assertion runs in a child. The child
    /// poisons the lock the way a panicking tool does, asks for it again, and must die on the way out.
    /// The parent checks how it died: returning a guard, or exiting some tidier way, both fail the test.
    #[test]
    fn a_poisoned_lock_stops_the_daemon() {
        if std::env::var_os("MCP_POISONED_CHILD").is_some() {
            // A tool panicking while it holds backend state, caught by the lib exactly as `tools_call`
            // catches it. The failed call goes back to its caller and the daemon is still up.
            let _ = std::panic::catch_unwind(|| {
                let _held = lock(&GUARDED, "the test lock");
                panic!("a bug inside a tool, while the lock is held");
            });
            // The next caller is the one that finds the poison. This must not return.
            let _found = lock(&GUARDED, "the test lock");
            unreachable!("`lock` returned a guard for a poisoned lock");
        }

        let child = Command::new(std::env::current_exe().expect("the path to this test binary"))
            // `--nocapture` because the abort never flushes libtest's capture buffer, so without it
            // the message we are checking for dies with the child.
            .args([
                "--exact",
                "tests::a_poisoned_lock_stops_the_daemon",
                "--nocapture",
            ])
            .env("MCP_POISONED_CHILD", "1")
            .output()
            .expect("re-running this test binary");

        assert_eq!(
            child.status.signal(),
            Some(SIGABRT),
            "expected the child to abort, but it ended as {:?}",
            child.status
        );
        // The journal is where a person looks afterwards, so the name has to be in it.
        let said = String::from_utf8_lossy(&child.stderr);
        assert!(
            said.contains("the test lock"),
            "the abort message must name the lock, but said: {said}"
        );
    }
}
