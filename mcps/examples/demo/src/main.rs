//! One minimal example of every MCP feature the lib serves. Copy this file to start a backend, then
//! delete what you do not need.
//!
//! Everything the daemon does is here: two doors, six tools, three resources, a template, and a prompt,
//! plus the three things a running call can do - report progress, log to its caller, and notice it was
//! cancelled. There is no protocol code, because a backend writes none: the same source serves both
//! protocol builds. The state is a notebook held in memory, a `Mutex<Vec<String>>` and nothing more, so
//! nothing about the storage distracts from the features this file exists to show.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use mcp::{
    Arg, Ctx, Door, Hints, Level, Mcp, Msg, Out, Prompt, Resource, Template, Tool, Value, changed,
    json,
};

/// The notebook, held in memory. A real backend puts a store here; the shape of the code around it does
/// not change.
static NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The resource a page watches. When it changes, the daemon says so and the page re-reads.
const NOTES_URI: &str = "mcp://notes";

/// Whether the notebook takes new notes. `set_writable` on the admin door changes it, and the main
/// door's tool list is built from it, so closing the notebook takes `write` out of that list entirely.
///
/// An `AtomicBool` rather than a `Mutex`, because there is no lock here to be poisoned and nothing to
/// keep in step with anything else. A switch that has to outlive a restart goes to a file instead,
/// through `mcp::xdg` and `mcp::store`; `mcps/caldav` does that with its task tools.
static WRITABLE: AtomicBool = AtomicBool::new(true);

fn writable() -> bool {
    WRITABLE.load(Ordering::Relaxed)
}

fn notes() -> std::sync::MutexGuard<'static, Vec<String>> {
    mcp::lock(&NOTES, "the notebook")
}

// ---- tools ----------------------------------------------------------------------------------------

/// The ordinary tool: read the arguments, do the work, answer with a line of text.
fn write(ctx: &Ctx) -> Result<Out, String> {
    let text = ctx.str("text")?;

    let id = {
        let mut notes = notes();
        notes.push(text.to_owned());
        notes.len() - 1
    };
    // The lock is dropped above, before `changed`. A subscribed page may re-read the notebook the moment
    // it hears, and holding the lock across the notification could deadlock.
    changed(NOTES_URI);
    changed(mcp::STATUS);

    Ok(format!("wrote note {id}").into())
}

/// Structured output. The tool declares `read_all_schema` and answers with data that fits it. The lib
/// also serialises that data into a text block, so a client that reads only `content` still sees it.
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

/// The shape `read_all` promises. A client reads it, and the Cockpit form is built from it too.
fn read_all_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "count": { "type": "integer", "description": "Total number of notes." },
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

/// A link instead of a payload. The caller reads the URI when it wants the note, so nothing it may not
/// need is copied into the answer.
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

/// The three things a long call can do: report progress, log to its caller, and stop when cancelled.
/// None of them costs anything when the caller did not ask to be told.
fn slowly(ctx: &Ctx) -> Result<Out, String> {
    let steps = ctx.i64("steps")?.clamp(1, 20);
    ctx.log(Level::Info, &format!("starting {steps} steps"));

    for step in 1..=steps {
        // Nothing interrupts a thread; the daemon only sets a flag, so a long call checks it between
        // steps. It returns quietly: the daemon drops the reply because the request was cancelled, and a
        // parting log record about a cancelled request is forbidden anyway.
        if ctx.cancelled() {
            return Ok(format!("stopped after {} of {steps} steps", step - 1).into());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        ctx.progress(step as f64, Some(steps as f64), &format!("step {step}"));
    }

    ctx.log(Level::Info, "done");
    Ok(format!("finished {steps} steps").into())
}

/// A failing tool answers the model, and is never a transport error. The model reads why and tries
/// something else.
fn fails(_: &Ctx) -> Result<Out, String> {
    Err("this tool fails on purpose, so you can see what a failure looks like".to_owned())
}

/// Open or close the notebook. While it is closed, `write` is not in the main door's tool list at all,
/// and calling it answers "no such tool" - the same answer as for a tool that was never declared.
fn set_writable(ctx: &Ctx) -> Result<Out, String> {
    let writable = ctx
        .args
        .get("writable")
        .and_then(Value::as_bool)
        .ok_or("`writable` is required and must be true or false")?;

    WRITABLE.store(writable, Ordering::Relaxed);
    changed(mcp::STATUS);
    Ok(if writable {
        "the notebook takes notes again; `write` is back on the main door".into()
    } else {
        "the notebook is closed; `write` has left the main door's tool list".into()
    })
}

/// Emptying the notebook is destructive, so it lives on the admin door and off the bare one. That keeps
/// it out of the tool list an ordinary agent is offered. It does not stop anyone: a door is not a
/// boundary, and whoever can open this socket can call this tool.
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

// ---- resources and templates ----------------------------------------------------------------------

/// The whole notebook as JSON, at a fixed URI. A page subscribes to this and re-reads when it changes.
fn all_notes(_: &Ctx) -> Result<String, String> {
    Ok(json!({ "notes": *notes() }).to_string())
}

/// The same notebook as plain text, to show that a resource need not be JSON.
fn notes_as_text(_: &Ctx) -> Result<String, String> {
    Ok(notes().join("\n"))
}

/// Something to read that is not the state: a backend can serve its own documentation.
fn readme(_: &Ctx) -> Result<String, String> {
    Ok(
        "# demo\n\nA notebook. `write` adds a note; each note is also at `mcp://note/<id>`."
            .to_owned(),
    )
}

/// One note, through a template. The `{id}` in the URI arrives in `ctx.args`, so this reads it the same
/// way a tool reads an argument.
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

/// Suggestions while someone types. The lib gives the text so far; this returns the ids that match. It
/// serves both the template's `{id}` and the prompt's argument, because both are ids into the notebook.
fn note_ids(_: &Ctx, typed: &str) -> Vec<String> {
    (0..notes().len())
        .map(|id| id.to_string())
        .filter(|id| id.starts_with(typed))
        .collect()
}

// ---- prompts --------------------------------------------------------------------------------------

/// A prompt, picked by a person where a tool is called by the model. It turns an argument into the
/// messages a client drops into the conversation.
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

// ---- what each door serves ------------------------------------------------------------------------

/// The one tool a closed notebook does not serve.
const WRITING_TOOLS: &[Tool] = &[Tool::new(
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
.doing(Hints::WRITES)];

/// What the notebook serves whether it is open or closed.
const READING_TOOLS: &[Tool] = &[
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

/// The main door's tools, asked for on each request.
///
/// This is the whole of what a backend writes to make a tool come and go. The lib does the rest: it
/// asks again after every tool call, and tells every client whose door can change when the answer
/// moves. Nothing here announces anything.
fn main_tools() -> Vec<Tool> {
    let mut tools = Vec::new();
    if writable() {
        tools.extend_from_slice(WRITING_TOOLS);
    }
    tools.extend_from_slice(READING_TOOLS);
    tools
}

const ADMIN_TOOLS: &[Tool] = &[
    Tool::new(
        "clear",
        "Remove every note.",
        || json!({ "type": "object", "additionalProperties": false }),
        clear,
    )
    .titled("Empty the notebook")
    .doing(Hints::DESTROYS),
    Tool::new(
        "set_writable",
        "Open or close the notebook. Closing it takes `write` out of the main door's tool list.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "writable": { "type": "boolean", "description": "true takes new notes, false does not." },
                },
                "required": ["writable"],
            })
        },
        set_writable,
    )
    .titled("Open or close the notebook")
    .doing(Hints::WRITES),
];

// Three resources here, plus the free `mcp://status`, makes four. One page holds three (see the lib's
// PAGE), so `resources/list` really answers in two pages - the paging path runs for real, not only in a
// test.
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

// Two doors, so two sockets. The bare `mcp-demo.sock` serves the five note tools; `mcp-demo-admin.sock`
// serves `clear`. `clear` is separated because it deletes every note: an agent on the bare socket has no
// `clear` in its list and cannot call it. Both doors also list the resources and the template, because
// the Cockpit page connects to the admin socket and reads the notebook from there.
const DOORS: &[Door] = &[
    Door::asking(None, main_tools)
        .resources(RESOURCES)
        .templates(TEMPLATES)
        .prompts(PROMPTS),
    Door::new(Some("admin"), ADMIN_TOOLS)
        .described("demo MCP - the admin door, for clearing the notebook")
        // `described` above goes to systemd; `instructing` here goes to the model. This door serves
        // one tool the other does not, so it says something the other's text would not: that is the
        // whole reason instructions are per door and not per backend.
        .instructing("The demo notebook's admin door. `clear` empties it, and there is no undo.")
        .resources(RESOURCES)
        .templates(TEMPLATES),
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
        // `writable` under the name `set_writable` takes it, so the Cockpit form starts at the truth.
        json!({ "notes": notes().len(), "writable": writable() })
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
