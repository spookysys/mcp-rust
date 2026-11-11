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
//! rebuilt from the source stores. The admin door is what a person sets: where each client keeps its history,
//! and what to do when the index has gone wrong.
//!
//! The agents' own files are read read-only, with one exception that the person turns on: the
//! archive in `archive.rs` moves old conversations to another place and then removes the local
//! copies. Apart from that, this daemon writes its settings and its search index.

mod admin;
mod archive;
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
             Use `find_chats` first when you need a conversation. All query words must occur in one \
             turn; the last word can be a prefix. Words in separate turns do not match together. \
             This is keyword search, without synonyms or translation. Omit `role` unless you know \
             who recorded the detail. ChatGPT web conversations are not included.\n\n\
             Every search also reads what the index has not caught up with, so a turn written a moment \
             ago is found without a refresh."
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
                              "description": "Restrict to one role. Omit to search all roles." },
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
            "Find local agent conversations, with match counts and excerpts. ChatGPT web conversations \
             are not included. Start with one distinctive word, such as a carrier or product name. \
             Leave role, client, directory, and date filters unset unless the user supplied them. \
             All query words must occur in the conversation; they can appear in separate turns. \
             Search separate clues in parallel and compare their session IDs. Try another spelling \
             or language when needed; this search does not infer synonyms. Use evidence turn numbers with \
             `read_chat` for a small window. Every search also reads the conversations whose source \
             changed since the index was built, so messages from a moment ago are found without a \
             refresh; `refresh` is for forcing the index itself up to date. If broad searches fail, \
             explain local-only coverage and ask which app the user used. No match does not prove the \
             conversation never existed."
        ),
        || {
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "order": 1,
                               "description": "Words to look for. All must occur in the conversation, possibly in separate turns." },
                    "client": client_arg(2, false),
                    "directory": { "type": "string", "order": 3,
                                   "description": "Only conversations that ran in a directory \
                                                   containing this." },
                    "since": { "type": "string", "order": 4,
                               "description": "Only turns from this time on." },
                    "until": { "type": "string", "order": 5, "description": "Only turns up to it." },
                    "role": { "type": "string", "enum": ["user", "assistant", "tool"], "order": 6,
                              "description": "Restrict to one role. Omit to search all roles." },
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
             from the index, so what comes back is what is on disk now. A conversation that was moved \
             to the archive is read from the index instead, which holds its text. The answer opens \
             with the conversation's name, the directory it ran in, and the two lines that carry on \
             with it.\n\n\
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
         seconds for it. Searching does not need this: every search reads the changed conversations \
         itself, and the daemon also reads them itself at most once an hour. Use it to force the index \
         up to date now, or when the index is empty. A first read can take a minute, so this may answer \
         `still reading`; call it again to follow it. It writes this daemon's own search index, \
         which is a cache that can be deleted at any moment. When the person has turned the archive \
         on, the same read also moves the conversations that are due to the archive.",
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
    Tool::new(
        "set_archive",
        "Save the archive settings: where old conversations go, which ones go, and whether the \
         archive is on. While it is on, each read of the histories copies the conversations that are \
         due to the destination with rclone, checks the copy, and then removes the local copy. A \
         conversation is due when its last turn is older than `older_than_days`, or when its client \
         holds more than `most_per_client` bytes and it is among that client's oldest. Archived \
         conversations stay searchable. Fields you leave out keep their saved values. Turning the \
         archive on removes conversations from the agents' own stores, so ask the person first, \
         show them what `plan_archive` says, and wait for a yes to that exact change.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "on": { "type": "boolean", "order": 1,
                            "description": "Whether the archive moves anything." },
                    "destination": { "type": "string", "order": 2,
                                     "description": "Where archived conversations go, as rclone \
                                                     names it: gdrive:Backups/agent-transcripts, or \
                                                     a local path." },
                    "older_than_days": { "type": "integer", "minimum": 1, "order": 3,
                                         "description": "Move conversations whose last turn is \
                                                         older than this. 30 by default." },
                    "most_per_client": { "type": "integer", "minimum": 0, "order": 4,
                                         "description": "The bytes one client may hold before its \
                                                         oldest conversations move too. 2.5 GB by \
                                                         default." },
                },
                "additionalProperties": false,
            })
        },
        admin::set_archive,
    )
    .titled("Set up the archive")
    .doing(Hints::WRITES)
    .confirming(),
    Tool::new(
        "plan_archive",
        "Say which conversations the archive would move now, per client, and how much space that \
         frees. It writes nothing, and it answers the same whether the archive is on or off.",
        || json!({ "type": "object", "additionalProperties": false }),
        admin::plan_archive,
    )
    .titled("What would move")
    .doing(Hints::READS),
    Tool::new(
        "restore_chat",
        "Copy one archived conversation back into its client's own store, so that the client can \
         resume it. The archive keeps its copy. OpenCode conversations cannot be restored, because \
         OpenCode has no import command. This writes into the agent's own files, so ask the person \
         first.",
        || {
            json!({
                "type": "object",
                "properties": { "client": client_arg(1, true), "session": session_arg() },
                "required": ["client", "session"],
            })
        },
        admin::restore_chat,
    )
    .titled("Bring a conversation back")
    .doing(Hints::WRITES),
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
            "Search configured local histories from OpenCode, Claude Code, Codex, and Agy. \
             ChatGPT web conversations are not included. Start with `find_chats` and one distinctive \
             keyword, without guessed filters. `find_chats` matches words across turns in one conversation. \
             Search independent clues in parallel instead of combining them into a long query. \
             Use evidence turn numbers with `read_chat`. `search` requires all words in one turn. \
             Every search also reads what the index has not caught up with, and the daemon appends \
             changed conversations into the index in the background at most once an hour. \
             Explain the coverage limit when broad searches fail. `continue_command` returns the \
             command to resume a conversation. Source histories remain unchanged, except that the \
             person can turn on an archive that moves old conversations elsewhere; those stay \
             searchable and readable here.",
        ),
    Door::new(Some("admin"), ADMIN_TOOLS)
        .described("history MCP - the admin door, where a person says where each history is")
        .instructing(
            "Where each of the four clients keeps its history, and what to do when the index has gone \
             wrong. `who` says what is set up and how much of it is indexed; `detect` looks where \
             each client usually keeps its history and writes nothing; `set_client` saves a path; \
             `forget_index` throws the cache away so the next read builds it again. The archive \
             moves old conversations to an rclone destination and removes the local copies: \
             `plan_archive` says what would move, `set_archive` sets it up and turns it on, and \
             `restore_chat` brings one conversation back. Ask the person before you turn the \
             archive on or restore anything. If the person says no, do not ask again in other words; \
             ask what they want instead.",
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
        let index = work::card();
        let clients = clients_card_with(&index);
        let mut out = json!({ "clients": clients, "index": index, "archive": archive::card() });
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
    clients_card_with(&counts)
}

fn clients_card_with(counts: &Value) -> Vec<Value> {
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
                "archived": held["archived"].as_i64().unwrap_or(0),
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
        // On first start: a client nobody has pointed anywhere is looked for where it usually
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
