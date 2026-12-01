//! The switches for the Drive tools that change something.
//!
//! Each switch has four positions. `hidden` removes its tool from the drive door: a call then answers
//! `no such tool`, the same as for a tool that never existed. `free` offers the tool, and nothing
//! tells the agent to ask the person first. `soft` offers the tool, and its description and the
//! door's instructions tell the agent to get a yes. `enforced` does the same and also marks the tool
//! `anthropic/requiresUserInteraction`, so the client must put every call to the person; Claude Code
//! enforces that, and other clients ignore it today. One value per action, so there is no impossible
//! combination to guard against.
//!
//! The switches are settings, so they live in the config directory through [`mcp::store`]. The admin
//! door's `offer_tools` changes them, and the status card reports them under the same names, so the
//! Cockpit page shows a dropdown each with no page code. `mcps/imap` does the same, and the two are
//! deliberately alike: a person who has learned one has learned the other.
//!
//! They do not start at the same position, and that is on purpose.
//!
//! `organising` and `trashing` start at `hidden`, so those tools are not on the door at all until
//! somebody puts them there. Moving a file or binning it is not undone by knowing it happened: the
//! file is fine, and the person who goes looking where they left it is not. An agent that cannot see
//! the tool cannot reach for it, which is a better default than one that asks.
//!
//! `writing` starts at `enforced` because it replaces a spreadsheet cell that this daemon cannot put back,
//! but reading and writing cells is what a person sets this up for. `downloading` starts at `free` because
//! it writes a file into a folder on this machine, never over another file, and reaches nobody. `uploading` starts at `enforced` because it goes the other way: a file
//! leaves this machine and lands where the person's Drive may already be shared with others.

use std::sync::Mutex;

use mcp::{Value, json, store, xdg};

const FILE: &str = "tools.json";

/// One switch's position.
///
/// The names say which is stricter, which the old ones did not: `on` and `ask` gave no hint that
/// `ask` was the tighter of the two, or that `on` still expects the agent to ask.
#[derive(Clone, Copy, PartialEq)]
pub enum Switch {
    /// The tool is not offered.
    Hidden,
    /// The tool is offered, and the client must put every call to the person.
    Enforced,
    /// The tool is offered, and the asking is left to its own description.
    Soft,
    /// The tool is offered, and nothing tells the agent to ask the person first.
    Free,
}

impl Switch {
    /// The old names are still read, because a settings file written before they changed is still
    /// a person's choice. Only the new ones are written.
    fn parse(text: &str) -> Result<Switch, String> {
        match text {
            "hidden" | "off" => Ok(Switch::Hidden),
            "enforced" | "ask" => Ok(Switch::Enforced),
            "soft" | "on" => Ok(Switch::Soft),
            "free" => Ok(Switch::Free),
            other => Err(format!(
                "`{other}` is not a switch position; use hidden, free, soft, or enforced"
            )),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Switch::Hidden => "hidden",
            Switch::Enforced => "enforced",
            Switch::Soft => "soft",
            Switch::Free => "free",
        }
    }

    /// Whether the agent is told to get a yes from the person. The door uses this to decide if a
    /// tool's description and the door's instructions carry the consent wording.
    pub fn asks(self) -> bool {
        matches!(self, Switch::Soft | Switch::Enforced)
    }
}

/// The switches, as they stand. A field's name here is the name `offer_tools` takes and the status
/// reports, which is what lets the Cockpit form start at the truth.
#[derive(Clone, Copy)]
pub struct Offered {
    /// `update_cell`, which replaces what is in a spreadsheet cell.
    pub writing: Switch,
    /// `rename_file`, `move_file`, and `create_folder`: the file itself is untouched, but a person
    /// looking for it in the place they left it will not find it.
    pub organising: Switch,
    /// `trash_file` and `restore_file`.
    pub trashing: Switch,
    /// `download_file`, which puts a copy of something from Drive on this machine's disk.
    pub downloading: Switch,
    /// `upload_file`, which puts a copy of a file from this machine into Drive, where others the drive
    /// is shared with may see it.
    pub uploading: Switch,
}

/// The switches, once read. `None` means the file has not been read yet.
static CACHE: Mutex<Option<Offered>> = Mutex::new(None);

/// The switches right now. The lib asks on every `tools/list` and `tools/call`, so this answers from
/// memory after the first read. A file that will not parse answers with the defaults, because losing
/// tools over a broken file would be a worse failure than offering them.
pub fn offered() -> Offered {
    let mut cached = mcp::lock(&CACHE, "the tool switches");
    if let Some(known) = *cached {
        return known;
    }
    let saved = xdg::config("gdrive")
        .and_then(|dir| store::load(&dir, FILE))
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    let read = from_saved(&saved);
    *cached = Some(read);
    read
}

/// The switches a saved value names. A key the file does not carry answers with its default, because
/// losing tools over a broken file would be a worse failure than offering them.
fn from_saved(saved: &Value) -> Offered {
    let position = |key: &str, fallback: Switch| {
        saved
            .get(key)
            .and_then(Value::as_str)
            .and_then(|text| Switch::parse(text).ok())
            .unwrap_or(fallback)
    };
    Offered {
        writing: position("writing", Switch::Enforced),
        organising: position("organising", Switch::Hidden),
        trashing: position("trashing", Switch::Hidden),
        downloading: position("downloading", Switch::Free),
        uploading: position("uploading", Switch::Enforced),
    }
}

/// Change the switches named in `wanted` and keep the rest. A value that is not a position is an
/// error naming the field, and nothing changes. Answers the new state.
pub fn set(wanted: &Value) -> Result<Offered, String> {
    change(|was| {
        let pick = |key: &str, keep: Switch| match wanted.get(key).and_then(Value::as_str) {
            None => Ok(keep),
            Some(text) => Switch::parse(text).map_err(|e| format!("`{key}`: {e}")),
        };
        was.writing = pick("writing", was.writing)?;
        was.organising = pick("organising", was.organising)?;
        was.trashing = pick("trashing", was.trashing)?;
        was.downloading = pick("downloading", was.downloading)?;
        was.uploading = pick("uploading", was.uploading)?;
        Ok(*was)
    })
}

/// Change the switches, with no other change able to run in between, and put the result in the cache.
///
/// The read, the change, and the write are one act under `mcp::store::update`, so two `offer_tools`
/// calls that arrive on two request threads both land rather than one overwriting the other.
fn change<T>(change: impl FnOnce(&mut Offered) -> Result<T, String>) -> Result<T, String> {
    store::update(&xdg::config("gdrive")?, FILE, |saved| {
        let mut offered = from_saved(saved);
        let done = change(&mut offered)?;
        *saved = describe(offered);
        *mcp::lock(&CACHE, "the tool switches") = Some(offered);
        Ok(done)
    })
}

/// The switches as JSON, under the names `offer_tools` takes: the settings file, the tool's answer,
/// and the status card's fields are the same shape on purpose.
pub fn describe(offered: Offered) -> Value {
    json!({
        "writing": offered.writing.name(),
        "organising": offered.organising.name(),
        "trashing": offered.trashing.name(),
        "downloading": offered.downloading.name(),
        "uploading": offered.uploading.name(),
    })
}
