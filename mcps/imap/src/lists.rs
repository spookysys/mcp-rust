//! The two domain lists a person keeps: always spam, and never spam.
//!
//! They are settings, so they live beside the accounts in the config directory rather than in the
//! code. The built-in lists in [`crate::spam`] are the ones nobody should have to type; these are the
//! ones about your own mail - the shop that will not stop sending, the newsletter you do want.

use mcp::{Value, json, store, xdg};

use crate::spam::Lists;

const FILE: &str = "domains.json";

/// Read both lists.
pub fn load() -> Result<Lists, String> {
    Ok(from_saved(
        &store::load(&xdg::config("imap")?, FILE)?.unwrap_or(Value::Null),
    ))
}

/// The lists a saved value names. A file that is not there, or a key it does not carry, is an empty
/// list.
fn from_saved(saved: &Value) -> Lists {
    let read = |key: &str| {
        saved
            .get(key)
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|item| item.as_str())
                    .map(|domain| domain.trim().to_ascii_lowercase())
                    .filter(|domain| !domain.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    };
    Lists {
        spam: read("spam"),
        allowed: read("allowed"),
    }
}

fn as_saved(lists: &Lists) -> Value {
    json!({
        "spam": lists.spam.iter().collect::<Vec<_>>(),
        "allowed": lists.allowed.iter().collect::<Vec<_>>(),
    })
}

/// Change both lists, with no other change able to run in between.
///
/// The read, the change, and the write are one act under `mcp::store::update`, so two edits that
/// arrive on two request threads both land rather than one overwriting the other.
pub fn edit<T>(change: impl FnOnce(&mut Lists) -> Result<T, String>) -> Result<T, String> {
    store::update(&xdg::config("imap")?, FILE, |saved| {
        let mut lists = from_saved(saved);
        let done = change(&mut lists)?;
        *saved = as_saved(&lists);
        Ok(done)
    })
}
