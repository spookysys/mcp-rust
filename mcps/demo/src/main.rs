//! One minimal example of every MCP feature this workspace serves. **Copy this file to start a
//! backend**, delete what you do not need, and the rest keeps working.
//!
//! Everything the daemon does is here: two doors, six tools, a resource, a resource template, a
//! prompt, and the three things a running call can do - report progress, say something to its caller,
//! and notice that the caller has gone. There is no protocol code, because a backend never writes any:
//! the same source serves MCP `2026-07-28` and the older `initialize` era, and which one is built is
//! decided by `cargo xtask install [--modern]`.
//!
//! The state is a notebook, held in memory. It is a `Mutex<Vec<String>>` and nothing more, because the
//! point here is the surface, not the storage.

use std::sync::Mutex;

use mcp::{
    Arg, Ctx, Door, Hints, Level, Mcp, Msg, Out, Prompt, Resource, Template, Tool, Value, changed,
    json,
};

/// The notebook. A real backend puts a store here; the shape of the code around it does not change.
static NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The resource a page watches. When it changes, the daemon says so and the page re-reads.
const NOTES_URI: &str = "mcp://notes";

fn notes() -> std::sync::MutexGuard<'static, Vec<String>> {
    // A poisoned lock stops the daemon rather than being shrugged off; see `subs.rs` for why. Here
    // that means `expect` is the honest call, not a shortcut.
    NOTES.lock().expect("the notebook lock is poisoned")
}

// ---- tools ------------------------------------------------------------------------------------------

/// The ordinary case: read the arguments, do the work, answer with a line of text.
fn write(ctx: &Ctx) -> Result<Out, String> {
    let text = ctx.str("text")?;

    let id = {
        let mut notes = notes();
        notes.push(text.to_owned());
        notes.len() - 1
    };
    // The lock is dropped *before* the notification: a subscriber's reader may call straight back in,
    // and holding a lock across a notification is how that becomes a deadlock.
    changed(NOTES_URI);
    changed(mcp::STATUS);

    Ok(format!("wrote note {id}").into())
}

/// Structured output. The tool declares an `outputSchema` below and answers with data that fits it, so
/// a caller gets JSON instead of prose. The lib also serialises it into a text block, because a client
/// that reads only `content` would otherwise see nothing.
fn read_all(_: &Ctx) -> Result<Out, String> {
    let notes = notes();
    Ok(json!({
        "count": notes.len(),
        "notes": notes.iter().enumerate()
            .map(|(id, text)| json!({ "id": id, "text": text }))
            .collect::<Vec<_>>(),
    })
    .into())
}

fn read_all_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "count": { "type": "integer", "description": "How many notes there are." },
            "notes": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "integer" },
                        "text": { "type": "string" },
                    },
                    "required": ["id", "text"],
                },
            },
        },
        "required": ["count", "notes"],
    })
}

/// A link instead of a payload. Large things travel by reference: the caller reads the uri when it
/// wants the content, and nothing is copied into the answer that nobody may need.
fn latest(_: &Ctx) -> Result<Out, String> {
    let id = notes()
        .len()
        .checked_sub(1)
        .ok_or_else(|| "the notebook is empty, so there is no latest note".to_owned())?;
    Ok(Out::link(
        format!("mcp://note/{id}"),
        format!("note {id}"),
        "application/json",
    ))
}

/// The three things a long call can do: say how far along it is, say something to its caller, and stop
/// when the caller has gone. None of them costs anything when nobody asked to be told.
fn slowly(ctx: &Ctx) -> Result<Out, String> {
    let steps = ctx.i64("steps")?.clamp(1, 20);
    ctx.log(Level::Info, &format!("starting {steps} steps"));

    for step in 1..=steps {
        // Nothing can interrupt a thread. The daemon can only say that the caller has gone, and it is
        // up to the tool to notice between steps.
        if ctx.cancelled() {
            // Nothing is said on the way out. Once a caller has cancelled, the protocol forbids any
            // further message about that request - a parting log record would be one.
            return Ok(format!("stopped after {} of {steps} steps", step - 1).into());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        ctx.progress(step as f64, Some(steps as f64), &format!("step {step}"));
    }

    ctx.log(Level::Info, "done");
    Ok(format!("finished {steps} steps").into())
}

/// A failing tool answers the model, and is never a transport error. The model reads why and picks a
/// different move; a JSON-RPC error would take that choice away from it.
fn fails(_: &Ctx) -> Result<Out, String> {
    Err("this tool fails on purpose, so you can see what a failure looks like".to_owned())
}

/// Emptying the notebook is destructive, so it lives on the admin door: a person may, an agent may not.
fn clear(_: &Ctx) -> Result<Out, String> {
    let gone = {
        let mut notes = notes();
        let gone = notes.len();
        notes.clear();
        gone
    };
    changed(NOTES_URI);
    changed(mcp::STATUS);
    Ok(format!("removed {gone} notes").into())
}

// ---- resources and templates --------------------------------------------------------------------------

/// A whole resource, at a fixed uri. A page subscribes to this one and re-reads whenever it changes.
fn all_notes(_: &Ctx) -> Result<String, String> {
    Ok(json!({ "notes": *notes() }).to_string())
}

/// The same notebook as plain text, to show that a resource is not obliged to be JSON.
fn notes_as_text(_: &Ctx) -> Result<String, String> {
    Ok(notes().join("\n"))
}

/// Something to read that is not the state at all: a backend can serve its own documentation.
fn readme(_: &Ctx) -> Result<String, String> {
    Ok(
        "# demo\n\nA notebook. `write` adds a note; each note is also at `mcp://note/<id>`."
            .to_owned(),
    )
}

/// One note, through a template. The variables in the uri arrive as arguments, so this reads exactly
/// like a tool.
fn one_note(ctx: &Ctx) -> Result<String, String> {
    let id: usize = ctx
        .str("id")?
        .parse()
        .map_err(|_| "the id must be a whole number".to_owned())?;
    let notes = notes();
    let text = notes
        .get(id)
        .ok_or_else(|| format!("there is no note {id}"))?;
    Ok(json!({ "id": id, "text": text }).to_string())
}

/// Suggestions while somebody types. The lib says which argument is being filled in and how much of it
/// has been typed; a backend just answers with what fits.
fn note_ids(_: &Ctx, typed: &str) -> Vec<String> {
    (0..notes().len())
        .map(|id| id.to_string())
        .filter(|id| id.starts_with(typed))
        .collect()
}

// ---- prompts ------------------------------------------------------------------------------------------

/// A prompt is picked by **a person**, where a tool is called by the model. A client shows it as a
/// slash command and puts the messages into the conversation.
fn review(ctx: &Ctx) -> Result<Vec<Msg>, String> {
    let id = ctx.str("id")?;
    let notes = notes();
    let text = id
        .parse::<usize>()
        .ok()
        .and_then(|id| notes.get(id))
        .ok_or_else(|| format!("there is no note {id}"))?;

    Ok(vec![Msg::user(format!(
        "Read this note and say in one sentence what it is asking for:\n\n{text}"
    ))])
}

// ---- what each door serves ------------------------------------------------------------------------------

const EVERYDAY: &[Tool] = &[
    Tool::new(
        "write",
        "Add a note to the notebook.",
        || {
            json!({
                "type": "object",
                "properties": { "text": { "type": "string", "description": "What the note says." } },
                "required": ["text"],
            })
        },
        write,
    )
    .titled("Write a note")
    .doing(Hints::WRITES),
    Tool::new(
        "read_all",
        "Every note, as structured data.",
        || json!({ "type": "object", "additionalProperties": false }),
        read_all,
    )
    .titled("Read the notebook")
    .returning(read_all_schema)
    .doing(Hints::READS),
    Tool::new(
        "latest",
        "A link to the most recent note, rather than its text.",
        || json!({ "type": "object", "additionalProperties": false }),
        latest,
    )
    .doing(Hints::READS),
    Tool::new(
        "slowly",
        "Count slowly, reporting progress. Cancel it to see a call stop early.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "steps": { "type": "integer", "description": "How many steps, 1 to 20." },
                },
                "required": ["steps"],
            })
        },
        slowly,
    )
    .doing(Hints::READS),
    Tool::new(
        "fails",
        "Always fails, so you can see how a failure reaches the model.",
        || json!({ "type": "object", "additionalProperties": false }),
        fails,
    )
    .doing(Hints::READS),
];

const SETTINGS: &[Tool] = &[Tool::new(
    "clear",
    "Remove every note.",
    || json!({ "type": "object", "additionalProperties": false }),
    clear,
)
.titled("Empty the notebook")
.doing(Hints::DESTROYS)];

// Four of them once the free `mcp://status` is counted, and a page holds three, so `resources/list`
// really does answer in two pages. Everything that lists - tools, resources, templates, prompts -
// pages the same way, and the lib does it for you.
const RESOURCES: &[Resource] = &[
    Resource::new(NOTES_URI, "notes", "Every note in the notebook.", all_notes)
        .titled("The notebook"),
    Resource {
        mime: "text/plain",
        ..Resource::new(
            "mcp://notes.txt",
            "notes.txt",
            "The same notebook, as plain text.",
            notes_as_text,
        )
    },
    Resource {
        mime: "text/markdown",
        ..Resource::new(
            "mcp://readme",
            "readme",
            "What this backend is, in a paragraph.",
            readme,
        )
    },
];

const TEMPLATES: &[Template] = &[Template::new(
    "mcp://note/{id}",
    "note",
    "One note, by its number.",
    one_note,
)
.titled("A single note")
.suggesting(note_ids)];

const ARGUMENTS: &[Arg] = &[Arg::new("id", "Which note to review.").required()];

const PROMPTS: &[Prompt] = &[Prompt::new(
    "review",
    "Ask the model to summarise one note.",
    ARGUMENTS,
    review,
)
.titled("Review a note")
.suggesting(note_ids)];

// A door is an MCP, not a permission level. The bare door is the everyday one; `admin` is where a
// person turns the knobs, which is a convention held by backends and by the page, never by the lib.
// Both serve the resources, because the page opens `admin` and still wants to watch the notebook.
const DOORS: &[Door] = &[
    Door::new(None, EVERYDAY)
        .reading(RESOURCES)
        .matching(TEMPLATES)
        .asking(PROMPTS),
    Door::new(Some("admin"), SETTINGS)
        .reading(RESOURCES)
        .matching(TEMPLATES),
];

struct Demo;

impl Mcp for Demo {
    const NAME: &'static str = "demo";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn doors() -> &'static [Door] {
        DOORS
    }

    /// Read on every page refresh, so keep it cheap.
    fn status() -> Value {
        json!({ "notes": notes().len() })
    }

    fn instructions() -> Option<&'static str> {
        Some(
            "A notebook. `write` adds a note, `read_all` returns them all, and each note is also readable at mcp://note/<id>.",
        )
    }
}

fn main() -> ! {
    mcp::run::<Demo>()
}
