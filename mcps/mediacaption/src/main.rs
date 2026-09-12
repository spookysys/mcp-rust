//! Captions for media files: prepared with ffmpeg, asked of a multimodal model, kept by hash.
//!
//! An agent hands this daemon media files by path, each with a kind, and gets a caption back: a
//! transcript for speech, a description for an image, a summary for a document. The caption is
//! kept in SQLite, keyed on the file's hash and the kind, so a second request for the same file
//! costs nothing, and a client that holds the caption, or the promise of one, can delete the file.
//! `mcps/mediacaption/README.md` is the specification; this tree implements it.
//!
//! Two doors. The bare `mcp-mediacaption.sock` is the work: looking up, captioning now, batching
//! for later, and letting go. `mcp-mediacaption-admin.sock` is what a person configures: the
//! providers with their keys, the kinds' settings and prompts, the two slots, and the journal.
//!
//! ```text
//! agent  --> mcpcat mediacaption --> mcp-mediacaption.sock       --> the captions
//! person --> the Cockpit page    --> mcp-mediacaption-admin.sock --> the providers and kinds
//! ```

mod admin;
mod db;
mod dialect;
mod gemini;
mod openai;
mod prepare;
mod settings;
mod work;

use mcp::{Door, Hints, Mcp, Tool, Value, json};

/// The rule the two tools that reach a provider carry, after their own description.
///
/// It rides in the description because that is what a client puts in front of the model on every
/// `tools/list`, so a long conversation cannot drift away from it. The door's instructions say it
/// too; they arrive once, this arrives at each listing.
macro_rules! leaves_machine {
    ($what:literal) => {
        concat!(
            $what,
            "\n\nThe prepared parts of each file leave this machine for the chosen provider, and \
             every request costs money. Before you call this, tell the person which files and \
             which provider, and wait for a yes. One yes covers the files it named and nothing \
             after them."
        )
    };
}

/// The rule the tools that destroy something carry. One yes, to this exact action.
macro_rules! ask_first {
    ($what:literal) => {
        concat!(
            $what,
            "\n\nThis cannot be undone. Say what you are about to remove and wait for a yes."
        )
    };
}

// ---- the arguments the schemas share ---------------------------------------------------------------

/// `add_provider` and `update_provider` share these three fields, and the same field means the
/// same thing in both: one description each, not a slightly different sentence per tool.
const URL_DESCRIPTION: &str = "The base URL: https://generativelanguage.googleapis.com/v1beta \
                                for Gemini, https://api.openai.com/v1 for OpenAI; a local server \
                                works too.";
const MODELS_DESCRIPTION: &str = "Models for `caption`, comma-separated.";
const BATCH_MODELS_DESCRIPTION: &str = "Models for `batch`, comma-separated.";
const KEY_DESCRIPTION: &str = "The API key. It goes to the login keyring, never into a file, and \
                                nothing reads one back.";

/// The `kind` argument: an enum of the five, so a client's cached list never goes stale.
fn kind_arg() -> Value {
    json!({
        "type": "string",
        "enum": prepare::KINDS.iter().map(|kind| kind.name).collect::<Vec<_>>(),
        "description": "Which kind of caption; `list_kinds` says what each accepts and asks for.",
    })
}

fn sha_arg() -> Value {
    json!({
        "type": "string",
        "description": "The item's SHA-256: 64 hex digits over the file's bytes, as `sha256sum` \
                        prints and as every reply here carries.",
    })
}

fn path_arg() -> Value {
    json!({
        "type": "string",
        "description": "An absolute path to a file on this machine, which the daemon reads itself.",
    })
}

/// The `items` list for the tools that address what the daemon holds.
fn held_items_arg() -> Value {
    json!({
        "type": "object",
        "properties": {
            "items": {
                "type": "array",
                "description": "At most 1000 items.",
                "items": {
                    "type": "object",
                    "properties": { "kind": kind_arg(), "sha256": sha_arg() },
                    "required": ["kind", "sha256"],
                },
            },
        },
        "required": ["items"],
    })
}

// ---- the bare door ---------------------------------------------------------------------------------

const MAIN_TOOLS: &[Tool] = &[
    Tool::new(
        "list_kinds",
        "The five kinds of caption, what each accepts, its settings in force, and its prompt. Call \
         this first: it also carries the sample-rate and bitrate tables a setting must come from.",
        || json!({ "type": "object", "additionalProperties": false }),
        work::list_kinds,
    )
    .titled("List the kinds")
    .doing(Hints::READS),
    Tool::new(
        "lookup",
        "The state of each named item, with the caption when there is one. Answers from the table \
         at once and never needs a file, so call it as often as you like; a batch that is due for a \
         poll is polled behind the answer, and the next `lookup` sees the result.",
        held_items_arg,
        work::lookup,
    )
    .titled("What the daemon has")
    .doing(Hints::READS.networked()),
    Tool::new(
        "inspect",
        "Everything recorded about each named item: the prompt and settings as sent, the parts the \
         model saw, the exact request and answer, the model version, and the times.",
        held_items_arg,
        work::inspect,
    )
    .titled("The record behind an item")
    .doing(Hints::READS),
    Tool::new(
        "caption",
        leaves_machine!(
            "One item, now: from the table if it is there, else prepared and asked of the \
             `synchronous` model. Give `path`, `sha256`, or both; the reply carries the hash to use \
             from then on.\n\n\
             A model can take longer than a client will wait. So this answers within `wait` \
             seconds whatever happens: with the caption if it is there, and otherwise with \
             `state: working` and the hash. The work goes on either way - call `lookup` with that \
             hash to collect the caption, and nothing is asked or paid for twice."
        ),
        || {
            json!({
                "type": "object",
                "properties": {
                    "kind": kind_arg(), "path": path_arg(), "sha256": sha_arg(),
                    "wait": { "type": "number", "minimum": 0,
                              "description": "Seconds to wait for the model before answering \
                                              `working`. 50 by default, which sits inside the \
                                              minute most clients allow a call. 0 waits for as \
                                              long as the ask itself may, which is ten minutes." },
                },
                "required": ["kind"],
            })
        },
        work::caption,
    )
    .titled("Caption one item now")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "batch",
        leaves_machine!(
            "Get many items going through the `batch` model and the provider's batch API: each \
             caption lands in the table whenever the provider answers, minutes to a day later, \
             collected by `lookup`. Hits come back with their captions at once. An item may give \
             `path`, `sha256`, or both; once a reply says `needs_original: false`, the file can be \
             deleted."
        ),
        || {
            json!({
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "description": "At most 1000 items.",
                        "items": {
                            "type": "object",
                            "properties": { "kind": kind_arg(), "path": path_arg(), "sha256": sha_arg() },
                            "required": ["kind"],
                        },
                    },
                },
                "required": ["items"],
            })
        },
        work::batch,
    )
    .titled("Batch items for later")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "discard",
        ask_first!(
            "Drop the kept parts of each named item now. With `drop_caption`, the row and its \
             caption go too, and for an item whose original is deleted that caption is the only \
             copy. An item already in a batch at the provider still costs what the provider \
             charges."
        ),
        || {
            let mut schema = held_items_arg();
            schema["properties"]["drop_caption"] = json!({
                "type": "boolean",
                "description": "Also delete the row and its caption. Default false.",
            });
            schema
        },
        work::discard,
    )
    .titled("Let an item go")
    .doing(Hints::DESTROYS),
];

// ---- the admin door --------------------------------------------------------------------------------

const ADMIN_TOOLS: &[Tool] = &[
    Tool::new(
        "update_kind",
        "Change some of one kind's settings or its prompt. Only the fields given change, and a \
         field the kind does not have is refused by name; `list_kinds` on the bare door says which \
         kind has which.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "kind": kind_arg(),
                    "prompt": { "type": "string", "format": "multiline",
                                "description": "The prompt sent with this kind's parts." },
                    "long_edge": { "type": "integer", "description": "Longest picture edge in px, 64 to 8000; never upscaled." },
                    "quality": { "type": "integer", "description": "JPEG quality, 1 to 100, where 100 is best." },
                    "channels": { "type": "integer", "description": "Audio channels, 1 or 2." },
                    "sample_rate": { "type": "integer", "description": "Audio sample rate in Hz, one of the MP3 rates." },
                    "bitrate": { "type": "integer", "description": "Audio bitrate in kbit/s, from MP3's table for the sample rate." },
                    "frames": { "type": "integer", "description": "Video frames sent to the model, 1 to 20." },
                },
                "required": ["kind"],
            })
        },
        admin::update_kind,
    )
    .titled("Change a kind")
    .doing(Hints::WRITES),
    Tool::new(
        "reset_kind",
        "Back to the shipped prompt and settings for one kind.",
        || json!({ "type": "object", "properties": { "kind": kind_arg() }, "required": ["kind"] }),
        admin::reset_kind,
    )
    .titled("Reset a kind")
    .doing(Hints::WRITES),
    Tool::new(
        "add_provider",
        "Add a provider: a name, a dialect, a base URL, its model names, and the API key, which \
         goes to the login keyring and never into a file.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "order": 1,
                                  "description": "A name of your choosing; it is the id." },
                    "dialect": { "type": "string", "enum": settings::DIALECTS, "order": 2,
                                 "description": "Which wire format the server speaks." },
                    "url": { "type": "string", "order": 3, "description": URL_DESCRIPTION },
                    "synchronous_models": { "type": "array", "items": { "type": "string" }, "order": 4,
                                          "description": MODELS_DESCRIPTION },
                    "batch_models": { "type": "array", "items": { "type": "string" }, "order": 5,
                                      "description": BATCH_MODELS_DESCRIPTION },
                    "key": { "type": "string", "format": "password", "order": 6,
                             "description": KEY_DESCRIPTION },
                },
                // Neither model list is required. What a provider must have is where to reach it;
                // the models are names a person copies from the provider's own page, often after
                // adding it, and the seeded providers start with both lists empty. A slot cannot
                // name a provider whose list for that slot is empty, and `update_slot` says so.
                "required": ["provider", "dialect", "url"],
            })
        },
        admin::add_provider,
    )
    .titled("Add a provider")
    .doing(Hints::WRITES),
    Tool::new(
        "update_provider",
        "Change a provider's URL, key, or model list. A model removed from the list empties any \
         slot that named it, and the reply says so.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "order": 1, "description": "Which provider." },
                    "url": { "type": "string", "order": 2, "description": URL_DESCRIPTION },
                    "synchronous_models": { "type": "array", "items": { "type": "string" }, "order": 3,
                                          "description": MODELS_DESCRIPTION },
                    "batch_models": { "type": "array", "items": { "type": "string" }, "order": 4,
                                      "description": BATCH_MODELS_DESCRIPTION },
                    "key": { "type": "string", "format": "password", "order": 5,
                             "description": KEY_DESCRIPTION },
                },
                "required": ["provider"],
            })
        },
        admin::update_provider,
    )
    .titled("Change a provider")
    .doing(Hints::WRITES),
    Tool::new(
        "test_provider",
        "Send one short text request to prove the URL, the key, and the model name work together. \
         Waits 20 s at most. With `batch`, it also asks the provider's batch API for one listing, \
         which spends nothing and proves that `batch` can use this provider at all.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "order": 1, "description": "Which provider." },
                    "model": { "type": "string", "order": 2,
                               "description": "Which of its models to ask." },
                    "batch": { "type": "boolean", "order": 3,
                               "description": "Check the batch API too, and take the model from \
                                               the batch list rather than the synchronous one." },
                },
                "required": ["provider", "model"],
            })
        },
        admin::test_provider,
    )
    .titled("Test a provider")
    .doing(Hints::READS.networked()),
    Tool::new(
        "remove_provider",
        ask_first!(
            "Remove a provider, its key, and any slot naming it. Refused while the provider still \
             has an open batch, because the provider holds paid answers nobody could fetch \
             afterwards; `collect` them first."
        ),
        || {
            json!({
                "type": "object",
                "properties": { "provider": { "type": "string", "description": "Which provider." } },
                "required": ["provider"],
            })
        },
        admin::remove_provider,
    )
    .titled("Remove a provider")
    .doing(Hints::DESTROYS),
    Tool::new(
        "update_slot",
        "Choose which provider and model answer `caption` (the `synchronous` slot) and which answer \
         `batch` (the `batch` slot).",
        || {
            // The schema is built on every listing, so the providers that exist right now are the
            // choices, and a person picks one rather than typing a name to match. `model` lists
            // every model of every provider; the Cockpit page narrows it to the picked provider's
            // own list once one is chosen, which is its own concern and does not belong here.
            let known = settings::all().map(|all| all.providers).unwrap_or_default();
            let mut provider = json!({ "type": "string", "order": 2,
                                        "description": "Which provider." });
            if !known.is_empty() {
                provider["oneOf"] = json!(known.iter().map(|p| json!({ "const": p.provider })).collect::<Vec<_>>());
            }
            let mut models: Vec<&str> = known
                .iter()
                .flat_map(|p| p.synchronous_models.iter().chain(&p.batch_models))
                .map(String::as_str)
                .collect();
            models.sort_unstable();
            models.dedup();
            let mut model = json!({ "type": "string", "order": 3,
                                     "description": "One of that provider's models for this slot." });
            if !models.is_empty() {
                model["enum"] = json!(models);
            }
            json!({
                "type": "object",
                "properties": {
                    "slot": { "type": "string", "enum": ["synchronous", "batch"], "order": 1,
                              "description": "Which slot to point." },
                    "provider": provider,
                    "model": model,
                },
                "required": ["slot", "provider", "model"],
            })
        },
        admin::update_slot,
    )
    .titled("Choose a slot")
    .doing(Hints::WRITES),
    Tool::new(
        "set_journal",
        "How much the daemon writes to its journal: `info` is calls and state changes, `debug` \
         adds claims and decisions, `trace` adds request URLs and command lines. Errors and \
         warnings are always written. Read it with Cockpit's own log viewer, or \
         `journalctl --user -u mcp-mediacaption`.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "level": { "type": "string", "enum": ["info", "debug", "trace"],
                               "description": "The level from now on; kept across restarts." },
                },
                "required": ["level"],
            })
        },
        admin::set_journal,
    )
    .titled("Set the journal level")
    .doing(Hints::WRITES)
    .grouped("Logging"),
    Tool::new(
        "collect",
        "Start a poll of every open batch now, behind this answer, and say how many there are. \
         What the polls find lands on the status card.",
        || json!({ "type": "object", "additionalProperties": false }),
        admin::collect,
    )
    .titled("Check the batches")
    .doing(Hints::WRITES.networked())
    .grouped("Work"),
    Tool::new(
        "list_work",
        "The items a person may want to act on: the batched, the failed, and the last finished \
         one. To run a failed item again, call `batch` with its hash on the bare door.",
        || json!({ "type": "object", "additionalProperties": false }),
        admin::list_work,
    )
    .titled("List the work")
    .doing(Hints::READS)
    .grouped("Work"),
    Tool::new(
        "forget",
        ask_first!(
            "Delete one item's row and parts, caption included, so the next request does the work \
             again."
        ),
        || {
            json!({
                "type": "object",
                "properties": { "kind": kind_arg(), "sha256": sha_arg() },
                "required": ["kind", "sha256"],
            })
        },
        admin::forget,
    )
    .titled("Forget an item")
    .doing(Hints::DESTROYS)
    .grouped("Work"),
];

const DOORS: &[Door] = &[
    Door::new(None, MAIN_TOOLS)
        .described("mediacaption MCP - captions for media files, for an agent")
        .instructing(
            "Captions for media files, kept by content hash: hand over a file and a kind, get the \
             caption, and the file itself is no longer needed here. Call `list_kinds` first. An \
             item is a `kind` with a `path`, a `sha256`, or both; every reply carries the hash, so \
             use it from then on, and once a reply says `needs_original: false` the daemon holds \
             what it needs and the file can be deleted. `caption` answers now and blocks; `batch` \
             sends many through the provider's batch API and `lookup`, called later, collects what \
             landed. `caption` and `batch` send the prepared parts of a person's files to a \
             provider on the internet and cost money: tell the person which files and which \
             provider, and wait for a yes before calling either.",
        ),
    Door::new(Some("admin"), ADMIN_TOOLS)
        .described("mediacaption MCP - the admin door, where a person configures providers and kinds")
        .instructing(
            "The providers, the kinds, the two slots, and the journal. To set up: `add_provider` \
             with the key, then `update_slot` for `synchronous` and for `batch`, then `test_provider`. \
             `remove_provider` refuses while the provider has an open batch; `collect` first. No \
             tool here returns a key. `set_journal` chooses how much the daemon writes to the \
             journal.",
        ),
];

struct Mediacaption;

impl Mcp for Mediacaption {
    const NAME: &'static str = "mediacaption";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn doors() -> &'static [Door] {
        DOORS
    }

    /// The settings, the item counts and totals, and whether ffmpeg is here. Nothing on this card
    /// touches the network, so the page loads whether the providers are up or not.
    fn status() -> Value {
        work::piggyback();
        let mut out = settings::describe();
        let mut trouble = Vec::new();
        match db::counts() {
            Ok(counts) => out["items"] = counts,
            Err(e) => trouble.push(e),
        }
        match db::totals() {
            Ok(totals) => out["totals"] = totals,
            Err(e) => trouble.push(e),
        }
        match db::open_batches() {
            Ok(open) => out["open_batches"] = json!(open),
            Err(e) => trouble.push(e),
        }
        if !trouble.is_empty() {
            let said = match out["problem"].as_str() {
                Some(prior) => format!("{prior}; {}", trouble.join("; ")),
                None => trouble.join("; "),
            };
            out["problem"] = json!(said);
        }
        out["ffmpeg"] = json!(on_path("ffmpeg"));
        out["tesseract"] = json!(on_path("tesseract"));
        out
    }
}

/// Whether a binary is on `PATH`. A `which` per status read is cheap, and the card saying `false`
/// is how a person learns why every prepare fails, or why an image's or a document's caption
/// never gets the text found on its original, full-resolution file.
fn on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

fn main() -> ! {
    // The start-up walk closes the loops a crash left open, before the first connection is
    // accepted. `--doors` only reports and binds nothing, so it walks nothing either.
    if !std::env::args().any(|arg| arg == "--doors") {
        work::startup_walk();
    }
    mcp::run::<Mediacaption>()
}
