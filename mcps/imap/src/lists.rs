//! The two domain lists a person keeps: always spam, and never spam.
//!
//! They are settings, so they live beside the accounts in the config directory rather than in the code.
//! The
//! built-in lists in [`crate::spam`] are the ones nobody should have to type; these are the ones about
//! your own mail - the shop that will not stop sending, the newsletter you do want.

use mcp::{Value, json};
use net::{store, xdg};

use crate::spam::Lists;

const FILE: &str = "domains.json";

/// Read both lists.
pub fn load() -> Result<Lists, String> {
    let Some(saved) = store::load(&xdg::config("imap")?, FILE)? else {
        return Ok(Lists::default());
    };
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
    Ok(Lists {
        spam: read("spam"),
        allowed: read("allowed"),
    })
}

/// Write both lists.
pub fn save(lists: &Lists) -> Result<(), String> {
    store::save(
        &xdg::config("imap")?,
        FILE,
        &json!({
            "spam": lists.spam.iter().collect::<Vec<_>>(),
            "allowed": lists.allowed.iter().collect::<Vec<_>>(),
        }),
    )
}
