//! The switches for the mail tools that send mail, that move it, and that delete it.
//!
//! Each switch has four positions. `hidden` removes its tools from the mail door: a call then answers
//! `no such tool`, the same as for a tool that never existed. `free` offers the tools, and nothing
//! tells the agent to ask the person first. `soft` offers the tools, and each tool's description and
//! the door's instructions tell the agent to get a yes. `enforced` does the same and also marks each
//! tool `anthropic/requiresUserInteraction`, so the client must put every call to the person; Claude
//! Code enforces that, and other clients ignore it today. One value per action, so there is no
//! impossible combination to guard against.
//!
//! The switches are settings, so they live in the config directory through [`mcp::store`].
//! `sending` and `deleting` start at `enforced`, because a sent mail cannot be recalled and a delete
//! removes something. `filing` starts at `soft`, because a moved message is still there, but a
//! person who looks for it where they left it does not find it.
//! The admin door's `offer_tools` changes them, and the status card reports them under the same
//! names, so the Cockpit page shows a dropdown each with no page code.

use std::sync::Mutex;

use mcp::{Value, json, store, xdg};

const FILE: &str = "tools.json";

/// One switch's position.
///
/// The names say which is stricter, which the old ones did not: `on` and `ask` gave no hint that
/// `ask` was the tighter of the two, or that `on` still expects the agent to ask.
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
    /// `send`, `reply`, and `forward`. `save_draft` is always offered: it sends nothing.
    pub sending: Switch,
    /// `move`. The message stays on the server, in a different folder.
    pub filing: Switch,
    /// `delete`. It is a switch of its own, because a delete removes something and a move does not.
    pub deleting: Switch,
}

/// The switches, once read. `None` means the file has not been read yet.
static CACHE: Mutex<Option<Offered>> = Mutex::new(None);

/// The switches right now. The lib asks on every `tools/list` and `tools/call`, so this answers from
/// memory after the first read. A file that will not parse answers all-`enforced`, because losing tools
/// over a broken file would be a worse failure than offering them with the question forced.
pub fn offered() -> Offered {
    let mut cached = mcp::lock(&CACHE, "the tool switches");
    if let Some(known) = *cached {
        return known;
    }
    let saved = xdg::config("imap")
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
///
/// `deleting` was part of `filing` once. A file from that time names `filing` and not `deleting`,
/// and its `filing` value is then the person's choice for both.
fn from_saved(saved: &Value) -> Offered {
    let named = |key: &str| {
        saved
            .get(key)
            .and_then(Value::as_str)
            .and_then(|text| Switch::parse(text).ok())
    };
    Offered {
        sending: named("sending").unwrap_or(Switch::Enforced),
        filing: named("filing").unwrap_or(Switch::Soft),
        deleting: named("deleting")
            .or_else(|| named("filing"))
            .unwrap_or(Switch::Enforced),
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
        was.sending = pick("sending", was.sending)?;
        was.filing = pick("filing", was.filing)?;
        was.deleting = pick("deleting", was.deleting)?;
        Ok(*was)
    })
}

/// Change the switches, with no other change able to run in between, and put the result in the cache.
///
/// The read, the change, and the write are one act under `mcp::store::update`, so two `offer_tools`
/// calls that arrive on two request threads both land rather than one overwriting the other.
fn change<T>(change: impl FnOnce(&mut Offered) -> Result<T, String>) -> Result<T, String> {
    store::update(&xdg::config("imap")?, FILE, |saved| {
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
        "sending": offered.sending.name(),
        "filing": offered.filing.name(),
        "deleting": offered.deleting.name(),
    })
}
