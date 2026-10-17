//! The setup this daemon serves calendars with: the API key, and the calendar keys.
//!
//! The list of calendar keys is the whole of what an agent can reach on the bare door: a key that
//! arrived in a mail is not suddenly reachable because the mail named it. That is why the keys are
//! settings and not tool arguments taken at face value - the person says which calendars this daemon
//! serves, and `add_calendar` and `remove_calendar` are the only way in.
//!
//! What each value is follows the one rule in AGENTS.md: a secret is in the keyring and nothing else
//! is. The API key names the application to Teamup and is a secret, so it is in the keyring, and the
//! settings carry only the fact that one was set - which is also what gates the lookup, so a daemon
//! with nothing set up never has to open the keyring at all. A calendar key names a share link, which
//! is both the address of the calendar and the permission to read it, so it is a secret too - but it is
//! also the key every tool call addresses a calendar by, and the daemon must know it to answer. Keeping
//! it in settings is the compromise the API's own shape forces: the key is part of every URL the daemon
//! builds, it is validated before it ever reaches one, and the settings directory is 0700.

use std::sync::Mutex;

use mcp::{Value, json, secret, store, xdg};

use crate::api::Teamup;

/// The keyring service every secret of this backend is filed under.
pub const SERVICE: &str = "mcp-teamup";
/// The settings file, under `$XDG_CONFIG_HOME/mcp-teamup/`.
const FILE: &str = "setup.json";
/// What names the API key in the keyring.
pub const API_ACCOUNT: &str = "api";

/// What the settings file holds: which calendars are served, and whether an API key was stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Setup {
    pub calendars: Vec<String>,
    pub api_key: bool,
}

/// The settings, once read. `None` means they have not been read yet, not that there are none.
static SETUP: Mutex<Option<Setup>> = Mutex::new(None);
/// The open connection, and a count of how often the key behind it has changed. A connection that was
/// out on a call when the count moved is not put back.
static SESSION: Mutex<(u64, Option<Teamup>)> = Mutex::new((0, None));

/// The settings as they stand.
///
/// A settings file that exists but does not parse is an error, never an empty default. Losing the
/// calendar list silently and reporting "not set up" would send somebody to add keys they already had.
pub fn setup() -> Result<Setup, String> {
    let mut cached = mcp::lock(&SETUP, "the Teamup setup");
    if let Some(known) = cached.as_ref() {
        return Ok(known.clone());
    }
    let loaded = match store::load(&xdg::config("teamup")?, FILE)? {
        None => Setup::default(),
        Some(saved) => from_saved(&saved)?,
    };
    *cached = Some(loaded.clone());
    Ok(loaded)
}

/// The settings a saved value names. The shape is one thing, written and read in one place, so the
/// file, the status card, and the tool answers cannot drift apart.
fn from_saved(saved: &Value) -> Result<Setup, String> {
    Ok(Setup {
        calendars: saved
            .get("calendars")
            .and_then(Value::as_array)
            .map(|keys| {
                keys.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .ok_or("the saved setup names no calendar list")?,
        api_key: saved
            .get("api_key")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// The value the settings file holds for a setup.
fn as_saved(setup: &Setup) -> Value {
    json!({ "calendars": setup.calendars, "api_key": setup.api_key })
}

/// Change the settings, with no other change able to run in between.
///
/// `mcp::store::update` holds the one settings lock across the read, the change, and the write, so two
/// changes that arrive on two request threads both land. What the change leaves is put in the cache
/// too, so the next read sees it without touching the file.
fn change<T>(change: impl FnOnce(&mut Setup) -> Result<T, String>) -> Result<T, String> {
    store::update(&xdg::config("teamup")?, FILE, |saved| {
        let mut setup = if saved.is_null() {
            Setup::default()
        } else {
            from_saved(saved)?
        };
        let done = change(&mut setup)?;
        *saved = as_saved(&setup);
        *mcp::lock(&SETUP, "the Teamup setup") = Some(setup);
        Ok(done)
    })
}

/// Store the API key, and note in the settings that one is stored.
///
/// The note is what lets everything else know there is something to look up, which is how a daemon
/// with nothing set up stays away from the keyring entirely: no lookup, no dialog on a machine that
/// has nothing to unlock.
pub fn set_api_key(key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("the API key cannot be empty".to_owned());
    }
    secret::save(SERVICE, API_ACCOUNT, "Teamup API key for mcp-teamup", key)?;
    change(|setup| {
        setup.api_key = true;
        Ok(())
    })?;
    drop_session();
    Ok(())
}

/// Whether an API key is stored. Never what it is.
pub fn api_key_present() -> Result<bool, String> {
    secret::present(SERVICE, API_ACCOUNT)
}

/// Add a calendar key. A paste of the share link is accepted: its last path part is the key.
///
/// The key is checked for shape but not against the server; `test_connection` and `list_calendars` are
/// the calls that prove a key works, and a settings tool that reaches the network would answer slowly
/// in exactly the situation - Teamup being down - when a person most wants the form to still work.
pub fn add_calendar(given: &str) -> Result<String, String> {
    let key = calendar_key(given)?;
    change(|setup| {
        if setup.calendars.iter().any(|one| *one == key) {
            return Err(format!("`{key}` is already set up in this daemon"));
        }
        setup.calendars.push(key.clone());
        Ok(key.clone())
    })
}

/// Remove a calendar key from the list. Nothing on Teamup changes.
pub fn remove_calendar(given: &str) -> Result<String, String> {
    let key = calendar_key(given)?;
    change(|setup| {
        let before = setup.calendars.len();
        setup.calendars.retain(|one| *one != key);
        if setup.calendars.len() == before {
            return Err(format!("no calendar `{key}` is set up in this daemon"));
        }
        Ok(key.clone())
    })
}

/// Forget everything this daemon knows: the keys and the API secret.
pub fn forget() -> Result<(), String> {
    secret::clear(SERVICE, API_ACCOUNT)?;
    change(|setup| {
        *setup = Setup::default();
        Ok(())
    })?;
    drop_session();
    Ok(())
}

/// The key as it goes into every URL Teamup answers on.
///
/// A key or identifier becomes one path segment, so one with a separator in it would address something
/// else entirely: `../x` would walk out of the calendar, and a `%` could be read as an escape. Teamup's
/// own keys are letters and digits with a `ks` prefix, and its identifiers are 6 characters, so
/// anything outside letters and digits is not a key a person could have been given.
pub fn calendar_key(given: &str) -> Result<String, String> {
    // A paste of the share link is the form Settings, then Sharing shows: the key is the last part of
    // its path, and any trailing slash is a paste artefact. Only a paste that is one is reduced,
    // though: a bare thing with a slash in it is not a key, and taking its last part would turn
    // `../events` into a key that looks harmless.
    let given = given.trim().trim_end_matches('/');
    let key = match given.rsplit_once('/') {
        Some((head, last)) => {
            let link = head.contains("://") || head.ends_with("teamup.com");
            if !link {
                return Err(not_a_key(given));
            }
            last
        }
        None => given,
    };
    let key = key.trim();
    let ok = (6..=40).contains(&key.len())
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !ok {
        return Err(not_a_key(given));
    }
    Ok(key.to_owned())
}

/// What to say about a value that is not a key, with an example of one that is.
fn not_a_key(given: &str) -> String {
    format!(
        "`{given}` is not a calendar key. It is the last part of a share link, such as \
         teamup.com/ks0123456789abcdef, or the 6-character identifier next to it."
    )
}

/// The settings behind the open connection have changed, so it is no longer the right connection.
fn drop_session() {
    let mut session = mcp::lock(&SESSION, "the Teamup connection");
    session.0 += 1;
    session.1 = None;
}

/// Run `work` against Teamup, opening the connection if it is not already open.
///
/// A second call arriving while one runs finds the slot empty and opens a connection of its own; when
/// both finish, the first one back keeps the slot and the other is dropped. That costs a handshake once
/// in a while and holds no lock across the network.
///
/// `work` failing does not drop the connection. A transport failure is handled where it happens,
/// because [`net::http::Client`] discards a socket it could not read a whole answer from, so what goes
/// back in the slot is always at a request boundary. Everything else that failed - no such event, a
/// refused key - failed after a complete answer, and throwing away a connection for it would cost the
/// next call a needless handshake.
pub fn with_teamup<T>(work: impl FnOnce(&mut Teamup) -> Result<T, String>) -> Result<T, String> {
    let (generation, taken) = {
        let mut session = mcp::lock(&SESSION, "the Teamup connection");
        (session.0, session.1.take())
    };
    let mut teamup = match taken {
        Some(teamup) => teamup,
        None => {
            let setup = setup()?;
            if !setup.api_key {
                return Err(
                    "no API key is set up yet. Get one at teamup.com/api-keys and set it with \
                     `set_api_key` on the Teamup page in Cockpit."
                        .to_owned(),
                );
            }
            let key = secret::lookup(SERVICE, API_ACCOUNT)?.ok_or(
                "the API key is no longer in the keyring. Set it again with `set_api_key` on the \
                 Teamup page in Cockpit.",
            )?;
            Teamup::new(&key)?
        }
    };

    let result = work(&mut teamup);

    let mut session = mcp::lock(&SESSION, "the Teamup connection");
    if session.0 == generation && session.1.is_none() {
        session.1 = Some(teamup);
    }
    result
}

/// What the status card shows. Local facts only: reading it must never wait on Teamup, because a page
/// reads it on every load and subscribes to it.
pub fn status() -> Value {
    let setup = match setup() {
        // A settings file that will not parse is worth saying on the card, because every tool will
        // fail with the same message and this is where a person looks first.
        Err(e) => return json!({ "configured": false, "problem": e }),
        Ok(setup) => setup,
    };

    let mut out = json!({ "calendars": setup.calendars });
    // The keyring is asked only when the settings say a key was stored, so a machine with nothing set
    // up never opens one. And a locked keyring is not a missing key: saying `false` for a key that is
    // really there would send somebody to set one they already have, so the field is sent only when
    // the keyring answered, and the reason goes in `keyring` when it did not.
    let mut ready = !setup.calendars.is_empty();
    if setup.api_key {
        match api_key_present() {
            Ok(stored) => out["api_key"] = json!(stored),
            Err(e) => out["keyring"] = json!(e),
        }
        ready &= out["api_key"].as_bool() == Some(true);
    }
    out["configured"] = json!(ready);
    out["next"] = json!(next_step(&setup, ready));
    out
}

/// The one thing to do next, in a sentence.
///
/// A card saying only `configured: false` leaves a person to work out which step they are on. This
/// names the next one and nothing else, so the page always has an answer to "what now".
fn next_step(setup: &Setup, ready: bool) -> String {
    if !setup.api_key {
        return "Get an API key at teamup.com/api-keys, and set it with `set_api_key` below."
            .to_owned();
    }
    if setup.calendars.is_empty() {
        return "Add one calendar key per calendar with `add_calendar` below. The key is the last part \
                of a share link, from Settings, then Sharing, of that calendar."
            .to_owned();
    }
    if !ready {
        return "The API key is no longer in the keyring; set it again with `set_api_key` below."
            .to_owned();
    }
    "Set up. A key that stops working on Teamup is replaced by setting it again below.".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key becomes a path segment, so a separator or an escape in it must never reach one. A paste of
    /// the share link is the form a person has, and that is reduced to the key itself.
    #[test]
    fn a_key_that_could_address_another_path_is_refused() {
        for hostile in ["ksabc/../other", "../events", "a b c", "a%2fb", "", "short"] {
            assert!(calendar_key(hostile).is_err(), "{hostile} passed");
        }
        for real in [
            "ks0123456789abcdef",
            "https://teamup.com/ks0123456789abcdef",
            "6ZuTvi",
        ] {
            assert!(calendar_key(real).is_ok(), "{real} was refused");
        }
    }

    /// A key that arrived as a share link is reduced to its last path part, which is what every later
    /// URL is built from.
    #[test]
    fn a_pasted_share_link_is_reduced_to_its_key() {
        assert_eq!(
            calendar_key("https://teamup.com/ks0123456789abcdef/").expect("a key"),
            "ks0123456789abcdef"
        );
    }
}
