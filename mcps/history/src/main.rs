//! Every conversation this machine's coding agents have had with you, searchable, and readable.
//!
//! Four agents keep a history here, each in its own format, and none of them can search the others.
//! This daemon reads all four, puts what was said into one index, and answers three questions: where
//! was this talked about, what was said there, and how do I carry on with that conversation.
//!
//! ```text
//! agent  --> ncat -U  --> mcp-history.sock        --> searching and reading
//! person --> the page --> mcp-history-admin.sock  --> where each history is
//! ```
//!
//! The two doors are sorted the way every door here is, by what they do to the world. The bare door
//! reads: it looks things up, reads them back, and says how to open a conversation again. It writes
//! nothing anywhere, except its own index, which is a cache in its own cache directory and can be
//! deleted at any moment. The admin door is what a person sets: where each client keeps its history,
//! and what to do when the index has gone wrong.
//!
//! Nothing here changes what the agents themselves have. These are other programs' files, read
//! read-only, and the one thing this daemon writes is the index it built from them.

mod admin;
mod index;
mod pb;
mod settings;
mod source;
mod work;

use mcp::{Door, Hints, Mcp, Tool, Value, json};
use net::Stamp;

use source::Client;

/// The rule the one tool that writes anything carries. It is a cache in this daemon's own directory
/// and never a client's history, which is what makes one yes enough and a sentence enough to say it.
macro_rules! reads_only {
    ($what:literal) => {
        concat!(
            $what,
            "\n\nNothing here is written anywhere: these are the agents' own files, opened read-only."
        )
    };
}

// ---- the tools an agent uses -----------------------------------------------------------------------

const MAIN_TOOLS: &[Tool] = &[
    Tool::new(
        "search",
        reads_only!(
            "Look for words in every conversation this machine's coding agents have had, and answer \
             with the turns that match: which client, which conversation, what it is called, where it \
             ran, when it was said, and the words around the match.\n\n\
             Every word given has to be in the turn, and the last one may be unfinished, so \
             `socket path` finds a turn holding both. `find_chats` is the same search rolled up per \
             conversation, which is the better first move when you do not yet know where to look."
        ),
        || {
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "order": 1,
                               "description": "Words to look for. All of them must be in the turn." },
                    "client": client_arg(2, false),
                    "directory": { "type": "string", "order": 3,
                                   "description": "Only conversations that ran in a directory \
                                                   containing this." },
                    "since": { "type": "string", "order": 4,
                               "description": "Only turns from this time on: 2026-10-01, or \
                                               2026-10-01T14:00." },
                    "until": { "type": "string", "order": 5,
                               "description": "Only turns up to this time." },
                    "role": { "type": "string", "enum": ["user", "assistant", "tool"], "order": 6,
                              "description": "Whose turns to look at." },
                    "sub": { "type": "boolean", "order": 7,
                             "description": "Include the turns of agents working inside a \
                                             conversation, which are left out by default." },
                    "limit": { "type": "integer", "order": 8,
                               "description": "How many turns to answer with; 25 by default, 200 at \
                                               most." },
                },
                "required": ["query"],
            })
        },
        work::search,
    )
    .titled("Search every conversation")
    .doing(Hints::READS),
    Tool::new(
        "find_chats",
        reads_only!(
            "The same search as `search`, rolled up per conversation: which conversations talked \
             about this, how many times each, and their opening match. This is the answer to \"where \
             did we discuss this\", and the one to call before reading anything."
        ),
        || {
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "order": 1,
                               "description": "Words to look for. All of them must be in the turn." },
                    "client": client_arg(2, false),
                    "directory": { "type": "string", "order": 3,
                                   "description": "Only conversations that ran in a directory \
                                                   containing this." },
                    "since": { "type": "string", "order": 4,
                               "description": "Only turns from this time on." },
                    "until": { "type": "string", "order": 5, "description": "Only turns up to it." },
                    "role": { "type": "string", "enum": ["user", "assistant", "tool"], "order": 6,
                              "description": "Whose turns to look at." },
                    "sub": { "type": "boolean", "order": 7,
                             "description": "Include agents working inside a conversation." },
                    "limit": { "type": "integer", "order": 8,
                               "description": "How many conversations to answer with; 15 by default." },
                },
                "required": ["query"],
            })
        },
        work::find_chats,
    )
    .titled("Which conversations talked about it")
    .doing(Hints::READS),
    Tool::new(
        "read_chat",
        reads_only!(
            "Read one conversation back, a window at a time, from the client's own store rather than \
             from the index, so what comes back is what is on disk now. The answer opens with the \
             conversation's name, the directory it ran in, and the two lines that carry on with it.\n\n\
             This is how a hit from `search` is turned into what was actually said. Start with \
             `around` the turn the hit named, and walk forward with `first` when the window ends \
             before the interesting part does."
        ),
        || {
            json!({
                "type": "object",
                "properties": {
                    "client": client_arg(1, true),
                    "session": { "type": "string", "order": 2,
                                 "description": "The conversation's id, as a search hit reports it." },
                    "around": { "type": "integer", "order": 3,
                                "description": "Centre the window on this turn number, as a hit's \
                                                `turn` reports it." },
                    "first": { "type": "integer", "order": 4,
                               "description": "Start the window at this turn. 1 is the beginning." },
                    "count": { "type": "integer", "order": 5,
                               "description": "How many turns to read; 30 by default." },
                    "chars": { "type": "integer", "order": 6,
                               "description": "How much of each turn to show; 4000 characters by \
                                               default." },
                },
                "required": ["client", "session"],
            })
        },
        work::read_chat,
    )
    .titled("Read a conversation")
    .doing(Hints::READS),
    Tool::new(
        "list_chats",
        reads_only!(
            "The conversations that changed most recently, newest first, with the name, the \
             directory and how many turns each has. For finding a conversation you remember the time \
             of but not the words of."
        ),
        || {
            json!({
                "type": "object",
                "properties": {
                    "client": client_arg(1, false),
                    "sub": { "type": "boolean", "order": 2,
                             "description": "Include the conversations of agents working inside \
                                             another conversation, which are left out by default." },
                    "limit": { "type": "integer", "order": 3,
                               "description": "How many to answer with; 20 by default." },
                },
                "additionalProperties": false,
            })
        },
        work::list_chats,
    )
    .titled("What changed recently")
    .doing(Hints::READS),
    Tool::new(
        "continue_command",
        reads_only!(
            "The command line and the directory that carry on with one conversation: `cd <where it \
             ran> && <the agent> --resume <id>`, spelled for whichever of the four it was. Every \
             search hit names a conversation this can be called with."
        ),
        || {
            json!({
                "type": "object",
                "properties": { "client": client_arg(1, true), "session": session_arg() },
                "required": ["client", "session"],
            })
        },
        work::continue_command,
    )
    .titled("How to carry on with it")
    .doing(Hints::READS),
    Tool::new(
        "refresh",
        "Read what has changed in the four histories since the last time, and wait up to `wait` \
         seconds for it. A first read of years of history takes a minute, so this may answer \
         `still reading`; call it again to follow it. It writes only this daemon's own search index, \
         which is a cache that can be deleted at any moment, and never a client's history.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "wait": { "type": "number", "minimum": 0, "maximum": 60,
                              "description": "Seconds to wait before answering `still reading`. 60 \
                                              by default." },
                },
                "additionalProperties": false,
            })
        },
        work::refresh_now,
    )
    .titled("Read what is new")
    .doing(Hints::WRITES),
];

// ---- the tools the page uses -----------------------------------------------------------------------

const ADMIN_TOOLS: &[Tool] = &[
    Tool::new(
        "who",
        "The four clients, where each one is pointed, whether anything is there, and what the index \
         holds from each.",
        || json!({ "type": "object", "additionalProperties": false }),
        admin::who,
    )
    .titled("What is set up")
    .doing(Hints::READS),
    Tool::new(
        "detect",
        "Look where the named clients usually keep their history, and say what was found there, how \
         many conversations, and how recent. It writes nothing: the paths it finds are for you to \
         look at and then save with `set_client`. With no `clients`, all four are looked for.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "clients": { "type": "array", "items": { "type": "string", "enum": names() },
                                 "description": "Which clients to look for. All four by default." },
                },
                "additionalProperties": false,
            })
        },
        admin::detect,
    )
    .titled("Autodetect where the histories are")
    .doing(Hints::READS),
    Tool::new(
        "set_client",
        "Point one client at its history, or leave it alone. Nothing is copied and nothing is \
         moved: this is the path the daemon reads.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "client": client_arg(1, true),
                    "path": { "type": "string", "order": 2,
                              "description": "Where this client keeps its history: the OpenCode \
                                              database file, and for the other three the directory \
                                              that holds the conversations. An empty path stops it \
                                              being read." },
                    "autodetect": { "type": "boolean", "order": 3,
                                    "description": "Whether the Autodetect button may move this \
                                                    path." },
                },
                "required": ["client"],
            })
        },
        admin::set_client,
    )
    .titled("Say where a history is")
    .doing(Hints::WRITES),
    Tool::new(
        "forget_index",
        "Throw the search index away. It is a cache in this daemon's own cache directory, so nothing \
         of anybody's history is lost: the next read builds it again out of the clients' own stores, \
         which takes a minute the first time. Do this when a search has gone wrong in a way you think \
         the index is responsible for. Ask the person before deleting the index.",
        || json!({ "type": "object", "additionalProperties": false }),
        admin::forget_index,
    )
    .titled("Throw the index away")
    .doing(Hints::DESTROYS)
    .confirming(),
];

/// The `client` argument, shared by every tool that takes one.
fn client_arg(order: i32, required: bool) -> Value {
    let mut arg = json!({
        "type": "string",
        "enum": names(),
        "order": order,
        "description": "Which agent's history.",
    });
    if !required {
        arg["description"] = json!("Which agent's history. All four if this is left out.");
    }
    arg
}

fn session_arg() -> Value {
    json!({
        "type": "string",
        "order": 2,
        "description": "The conversation's id, as a search hit reports it.",
    })
}

/// The four names, which is what every `client` argument offers.
fn names() -> Vec<&'static str> {
    Client::ALL.iter().map(|c| c.name()).collect()
}

const DOORS: &[Door] = &[
    Door::new(None, MAIN_TOOLS)
        .described("history MCP - the conversations this machine's coding agents had, for an agent")
        .instructing(
            "Every conversation the coding agents on this machine have had, in one place: OpenCode, \
             Claude Code, Codex and Agy, searched together.\n\n\
             Start with `find_chats`, which says which conversations talked about something, then \
             `read_chat` to read the turn you want, then `continue_command` for the two lines that \
             carry it on. `search` is the same search without the roll-up, for when you want the \
             turns rather than the conversations. Nothing here writes to anybody's history: the four \
             stores are opened read-only, and a time is reported as the wall clock it happened on.",
        ),
    Door::new(Some("admin"), ADMIN_TOOLS)
        .described("history MCP - the admin door, where a person says where each history is")
        .instructing(
            "Where each of the four clients keeps its history, and what to do when the index has gone \
             wrong. `who` says what is set up and how much of it is indexed; `detect` looks where \
             each client usually keeps its history and writes nothing; `set_client` saves a path; \
             `forget_index` throws the cache away so the next read builds it again. Nothing here \
             touches a client's own files.",
        ),
];

struct History;

impl Mcp for History {
    const NAME: &'static str = "history";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn doors() -> &'static [Door] {
        DOORS
    }

    /// The settings, what the index holds, and how far along a read is. Every field here is a small
    /// file read or a count over the index, so the page can ask for this as often as it likes.
    fn status() -> Value {
        let mut out = json!({ "clients": clients_card(), "index": work::card() });
        let mut trouble: Vec<String> = Vec::new();
        if let Err(why) = settings::all() {
            trouble.push(why);
        }
        if let Some(problem) = out["index"]["problem"].as_str() {
            trouble.push(problem.to_owned());
        }
        if !trouble.is_empty() {
            out["problem"] = json!(trouble.join("; "));
        }
        out
    }
}

/// The four clients, as the page and `who` show them: where each is pointed, whether anything is
/// there, and what the index has read from it.
pub(crate) fn clients_card() -> Vec<Value> {
    let counts = index::counts().unwrap_or(Value::Null);
    let settings = settings::all().unwrap_or_default();
    settings
        .into_iter()
        .map(|(client, setting)| {
            let held = &counts["by_client"][client.name()];
            let there = match setting.path.trim() {
                "" => String::new(),
                // The path's own shape decides whether there is anything at it: a file for OpenCode,
                // a directory for the other three.
                path => match std::fs::metadata(path) {
                    Ok(meta) if meta.is_dir() => "a directory".to_owned(),
                    Ok(_) => "a file".to_owned(),
                    Err(_) => "not there".to_owned(),
                },
            };
            let mut said = json!({
                "client": client.name(),
                "label": client.label(),
                "path": setting.path,
                "autodetect": setting.autodetect,
                "there": there,
                "sessions": held["sessions"].as_i64().unwrap_or(0),
                "turns": held["turns"].as_i64().unwrap_or(0),
                "resume": client.resume(),
            });
            if let Some(newest) = held["newest"].as_i64().filter(|n| *n > 0) {
                said["newest"] = json!(net::tz::format(Stamp::from_unix(newest)));
            }
            said
        })
        .collect()
}

fn main() -> ! {
    // `--doors` only reports and binds nothing, so the startup work is skipped: it asks the daemon
    // what it serves, and a walk over four histories is not part of that answer.
    if !std::env::args().any(|arg| arg == "--doors") {
        // Once, at install: a client nobody has pointed anywhere is looked for where it usually
        // keeps its history. After that the file is a person's and this does nothing.
        match settings::seed() {
            Ok(seeded) if !seeded.is_empty() => {
                for (client, path) in &seeded {
                    eprintln!(
                        "history: {} {}",
                        client.label(),
                        match path {
                            Some(path) => format!("is read from {path}"),
                            None => "was not found anywhere; set its path on the page".to_owned(),
                        }
                    );
                }
            }
            Ok(_) => {}
            Err(why) => eprintln!("history: could not work out where the histories are: {why}"),
        }
        // Then read what has changed, so the first search has something to answer with.
        work::start_background();
    }
    mcp::run::<History>()
}
