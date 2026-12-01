//! What the calendar door offers: the switches for the tools that change something.
//!
//! A consent switch has four positions. `hidden` removes its tools from the calendar door: a call
//! then answers `no such tool`, the same as for a tool that never existed. `free` offers the tools,
//! and nothing tells the agent to ask the person first. `soft` offers the tools, and each tool's
//! description and the door's instructions tell the agent to get a yes. `enforced` does the same and
//! also marks each tool `anthropic/requiresUserInteraction`, so the client must put every call to the
//! person; Claude Code enforces that, and other clients ignore it today. One value per action, so
//! there is no impossible combination to guard against.
//!
//! The switches are settings, so they live in the config directory through [`mcp::store`]. The admin
//! door's `offer_tools` changes them, and the status card reports them under the same names, so the
//! Cockpit page shows a dropdown each with no page code. `mcps/caldav` and `mcps/imap` do the same,
//! and the three are deliberately alike: a person who has learned one has learned the others.
//!
//! `writing` starts at `soft`: an event in the person's own calendar can be changed back, but an
//! agent that fills a calendar without a word surprises the person. `deleting` starts at `enforced`,
//! because a removed event is gone from Teamup.

use std::sync::Mutex;

use mcp::{Value, json, store, xdg};

/// Kept apart from the setup on purpose: what the door offers is a preference about this daemon,
/// not about Teamup, so forgetting the setup must not reset it.
const FILE: &str = "tools.json";

/// One switch's position.
///
/// The names say which is stricter: `soft` still expects the agent to ask, and `enforced` makes the
/// client ask for it.
#[derive(Clone, Copy, PartialEq)]
pub enum Switch {
    /// The tools are not offered.
    Hidden,
    /// The tools are offered, and the client must put every call to the person.
    Enforced,
    /// The tools are offered, and the asking is left to each tool's own description.
    Soft,
    /// The tools are offered, and nothing tells the agent to ask the person first.
    Free,
}

impl Switch {
    fn parse(text: &str) -> Result<Switch, String> {
        match text {
            "hidden" => Ok(Switch::Hidden),
            "enforced" => Ok(Switch::Enforced),
            "soft" => Ok(Switch::Soft),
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

/// What the door offers, as it stands. A field's name here is the name `offer_tools` takes and the
/// status reports, which is what lets the Cockpit form start at the truth.
#[derive(Clone, Copy)]
pub struct Offered {
    /// `create_event` and `update_event`.
    pub writing: Switch,
    /// `delete_event`.
    pub deleting: Switch,
}

/// The settings, once read. `None` means the file has not been read yet.
static CACHE: Mutex<Option<Offered>> = Mutex::new(None);

/// What the door offers right now. The lib asks on every `tools/list` and `tools/call`, so this
/// answers from memory after the first read. A file that will not parse answers with the defaults,
/// because losing tools over a broken file would be a worse failure than offering them.
pub fn offered() -> Offered {
    let mut cached = mcp::lock(&CACHE, "the tool switches");
    if let Some(known) = *cached {
        return known;
    }
    let saved = xdg::config("teamup")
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
        writing: position("writing", Switch::Soft),
        deleting: position("deleting", Switch::Enforced),
    }
}

/// Change the consent switches named in `wanted` and keep the rest. A value that is not a position is
/// an error naming the field, and nothing changes. Answers the new state.
///
/// The read, the change, and the write are one act under `mcp::store::update`, so two `offer_tools`
/// calls that arrive on two request threads both land rather than one overwriting the other.
pub fn set(wanted: &Value) -> Result<Offered, String> {
    store::update(&xdg::config("teamup")?, FILE, |saved| {
        let was = from_saved(saved);
        let pick = |key: &str, keep: Switch| match wanted.get(key).and_then(Value::as_str) {
            None => Ok(keep),
            Some(text) => Switch::parse(text).map_err(|e| format!("`{key}`: {e}")),
        };
        let now = Offered {
            writing: pick("writing", was.writing)?,
            deleting: pick("deleting", was.deleting)?,
        };
        *saved = describe(now);
        *mcp::lock(&CACHE, "the tool switches") = Some(now);
        Ok(now)
    })
}

/// The settings as JSON, under the names `offer_tools` takes: the settings file, the tool's answer,
/// and the status card's fields are the same shape on purpose.
pub fn describe(offered: Offered) -> Value {
    json!({
        "writing": offered.writing.name(),
        "deleting": offered.deleting.name(),
    })
}
