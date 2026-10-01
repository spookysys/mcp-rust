//! The switches for the page tools that act on a page.
//!
//! Each switch has three positions. `hidden` removes its tools from the page door: a call then answers
//! `no such tool`, the same as for a tool that never existed. `enforced` offers the tools and marks
//! each one `anthropic/requiresUserInteraction`, so the client must put every call to the person;
//! Claude Code enforces that, and other clients ignore it today. `soft` offers the tools and leaves
//! the asking to each tool's own description. One value per action, so there is no impossible
//! combination to guard against.
//!
//! The switches are settings, so they live in the config directory through [`mcp::store`]. The admin
//! door's `offer_tools` changes them, and the status card reports them under the same names, so the
//! Cockpit page shows a dropdown each with no page code. `mcps/imap` does the same, and the two are
//! deliberately alike: a person who has learned one has learned the other.
//!
//! They do not start at the same position, and that is on purpose.
//!
//! `acting` starts at `soft`. Driving a page is a snapshot, a click, a snapshot, a click, and a dialog
//! in front of each of those is a dialog people learn to click past. Each tool's own description asks
//! for a yes before every action, and a second one before anything that sends or buys, and that is
//! where the rule is met on every listing.
//!
//! `scripting` starts at `enforced`, because `evaluate` runs whatever it is given as the signed-in
//! person: it can read a form's contents and do anything a click could do. That is the one tool here
//! that can do anything, so every call to it goes to the person unless they say otherwise.

use std::sync::Mutex;

use mcp::{Value, json, store, xdg};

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
}

impl Switch {
    fn parse(text: &str) -> Result<Switch, String> {
        match text {
            "hidden" => Ok(Switch::Hidden),
            "enforced" => Ok(Switch::Enforced),
            "soft" => Ok(Switch::Soft),
            other => Err(format!(
                "`{other}` is not a switch position; use hidden, soft, or enforced"
            )),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Switch::Hidden => "hidden",
            Switch::Enforced => "enforced",
            Switch::Soft => "soft",
        }
    }
}

/// The switches, as they stand. A field's name here is the name `offer_tools` takes and the status
/// reports, which is what lets the Cockpit form start at the truth.
#[derive(Clone, Copy)]
pub struct Offered {
    /// The tools that open a page, click, type, press a key, answer a dialog, and manage tabs:
    /// everything on the page door that changes a page, except `evaluate`.
    pub acting: Switch,
    /// `evaluate`, which runs a script in the page as the signed-in person.
    pub scripting: Switch,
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
    let saved = xdg::config("browser")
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
        acting: position("acting", Switch::Soft),
        scripting: position("scripting", Switch::Enforced),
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
        was.acting = pick("acting", was.acting)?;
        was.scripting = pick("scripting", was.scripting)?;
        Ok(*was)
    })
}

/// Change the switches, with no other change able to run in between, and put the result in the cache.
///
/// The read, the change, and the write are one act under `mcp::store::update`, so two `offer_tools`
/// calls that arrive on two request threads both land rather than one overwriting the other.
fn change<T>(change: impl FnOnce(&mut Offered) -> Result<T, String>) -> Result<T, String> {
    store::update(&xdg::config("browser")?, FILE, |saved| {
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
        "acting": offered.acting.name(),
        "scripting": offered.scripting.name(),
    })
}
