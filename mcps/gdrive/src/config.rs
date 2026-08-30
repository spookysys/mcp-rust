//! The Google account this backend serves, and the one signed-in connection to it.
//!
//! Setting it up is two halves, because they come from two places and change at different times. The
//! OAuth client - an id and a secret - identifies this program to Google, and a person makes it once in
//! the Google Cloud console. The account - a mail address and a refresh token - is who the program acts
//! as, and it changes whenever the person authorises it again. Each half has its own admin tool, so
//! replacing a revoked refresh token does not ask for the client secret again.
//!
//! Where each value lives follows the one rule in AGENTS.md: a secret is in the keyring and nothing
//! else is. The client secret and the refresh token are secrets. The client id is not - OAuth sends it
//! in the clear on every request and Google's own documentation says it is public - so it is a setting,
//! and a person can read it off the status card to check they pasted the right one.
//!
//! One connection is kept, in a slot behind one lock, exactly as `mcps/caldav` keeps its own. A call
//! takes it out of the slot, releases the lock, does its work, and puts it back, so the lock is never
//! held across the network and the admin tools never wait behind a slow request.

use std::path::PathBuf;
use std::sync::Mutex;

use mcp::{Value, json, secret, store, xdg};

use crate::api::Google;

/// The keyring service every secret of this backend is filed under.
pub const SERVICE: &str = "mcp-gdrive";
/// The settings file, under `$XDG_CONFIG_HOME/mcp-gdrive/`.
const FILE: &str = "account.json";

/// What the settings file holds: which service account this daemon acts as.
///
/// Its address, not its key. The key is a secret and lives in the keyring under this address; this is
/// the identifier that finds it, and it is what the status card shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Setup {
    pub service_account: String,
}

impl Setup {
    /// True when an account is named. It does not say the keyring has the key, and it does not say
    /// Google still accepts it; `test_connection` is the call that says that.
    pub fn complete(&self) -> bool {
        !self.service_account.is_empty()
    }
}

/// Everything one signed-in connection needs, gathered from the settings and the keyring.
#[derive(Clone)]
pub struct Creds {
    pub email: String,
    pub key: String,
}

/// The settings, once read. `None` means they have not been read yet, not that there are none.
static SETUP: Mutex<Option<Setup>> = Mutex::new(None);
/// The open connection, and a count of how often the settings behind it have changed. A connection
/// that was out on a call when the count moved is not put back.
static SESSION: Mutex<(u64, Option<Google>)> = Mutex::new((0, None));

/// What the admin door has set up so far.
///
/// A settings file that exists but does not parse is an error, never an empty default. Reporting "not
/// set up" for a file we could not read would send somebody to paste in credentials they already have.
pub fn setup() -> Result<Setup, String> {
    let mut cached = mcp::lock(&SETUP, "the Google account");
    if let Some(known) = cached.as_ref() {
        return Ok(known.clone());
    }

    let text = |saved: &Value, key: &str| {
        saved
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let loaded = match store::load(&xdg::config("gdrive")?, FILE)? {
        None => Setup::default(),
        Some(saved) => Setup {
            service_account: text(&saved, "service_account"),
        },
    };
    *cached = Some(loaded.clone());
    Ok(loaded)
}

/// Write one half of the settings, keeping the other half as it is.
fn save(changed: impl FnOnce(&mut Setup)) -> Result<(), String> {
    let mut setup = setup()?;
    changed(&mut setup);
    store::save(
        &xdg::config("gdrive")?,
        FILE,
        &json!({ "service_account": setup.service_account }),
    )?;
    *mcp::lock(&SETUP, "the Google account") = Some(setup);
    drop_session();
    Ok(())
}

/// Forget the service account and delete its key from the keyring.
pub fn forget() -> Result<(), String> {
    let setup = setup()?;
    if !setup.service_account.is_empty() {
        secret::clear(SERVICE, &setup.service_account)?;
    }
    store::forget(&xdg::config("gdrive")?, FILE)?;
    *mcp::lock(&SETUP, "the Google account") = Some(Setup::default());
    drop_session();
    Ok(())
}

/// Everything one connection needs, or a message naming what is missing.
pub fn credentials() -> Result<Creds, String> {
    let setup = setup()?;
    if !setup.complete() {
        return Err(
            "no service account is set up yet. Open the Drive page in Cockpit: make a \
                    service account in the Google Cloud console, give its JSON key to \
                    `set_service_account`, and share the folders you want reached with its address."
                .to_owned(),
        );
    }
    let key = secret::lookup(SERVICE, &setup.service_account)?.ok_or_else(|| {
        format!(
            "there is no key in the keyring for the service account {}. Set it again with \
             `set_service_account` on the Drive page in Cockpit.",
            setup.service_account
        )
    })?;
    Ok(Creds {
        email: setup.service_account,
        key,
    })
}

/// The newest service account key sitting in the person's downloads, if there is one.
///
/// Google's console gives you a file, and the step after it - find the file, open it, copy what is
/// inside, paste it into a box - is the one that goes wrong. There is nothing to look up: a service
/// account key says what it is in its own first field, so the daemon can find the file the person
/// just downloaded and use it.
pub fn downloaded_key() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .ok_or("HOME is not set, so there is nowhere to look")?;
    let downloads = PathBuf::from(home).join("Downloads");
    let listing = std::fs::read_dir(&downloads)
        .map_err(|e| format!("cannot look in {}: {e}", downloads.display()))?;

    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in listing.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|kind| kind != "json") {
            continue;
        }
        // Read it rather than guess from the name: the name Google gives the file is the project's,
        // and a person may have renamed it anyway.
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let is_key = serde_json::from_str::<Value>(&text).is_ok_and(|key| {
            key.get("type").and_then(Value::as_str) == Some("service_account")
                && key.get("client_email").is_some()
        });
        if !is_key {
            continue;
        }
        let when = entry
            .metadata()
            .and_then(|about| about.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(newest, _)| when > *newest) {
            best = Some((when, path));
        }
    }
    best.map(|(_, path)| path).ok_or_else(|| {
        format!(
            "no service account key in {}. Make one in the Google Cloud console - the key downloads \
             as a JSON file - and then try again, or give the path of the file.",
            downloads.display()
        )
    })
}

/// Set the service account this daemon acts as, from the JSON key Google hands out.
///
/// The whole key file is taken rather than its parts, because that is what a person has: they press
/// "create key" and a file lands in their downloads. Picking the two fields out of it here saves them
/// opening it to find out which ones matter.
pub fn set_service_account(key_file: &str) -> Result<String, String> {
    let key: Value = serde_json::from_str(key_file)
        .map_err(|e| format!("that is not the JSON key file Google gives you: {e}"))?;
    let email = key
        .get("client_email")
        .and_then(Value::as_str)
        .ok_or("the key file names no `client_email`, so it is not a service account key")?
        .to_owned();
    let private = key
        .get("private_key")
        .and_then(Value::as_str)
        .ok_or("the key file carries no `private_key`")?;
    if !private.contains("PRIVATE KEY") {
        return Err("the `private_key` in that file is not a PEM key".to_owned());
    }

    let previous = setup()?.service_account;
    if !previous.is_empty() && previous != email {
        secret::clear(SERVICE, &previous)?;
    }
    secret::save(
        SERVICE,
        &email,
        &format!("Google service account key for {email}"),
        private,
    )?;
    save(|setup| setup.service_account = email.clone())?;
    Ok(email)
}

/// The settings behind the open connection have changed, so it is no longer the right connection.
fn drop_session() {
    let mut session = mcp::lock(&SESSION, "the Google connection");
    session.0 += 1;
    session.1 = None;
}

/// Run `work` against Google, signing in first if there is no connection open.
///
/// A second call arriving while one runs finds the slot empty and signs in on its own; when both
/// finish, the first one back keeps the slot and the other is dropped. That costs a handshake and a
/// token exchange once in a while, and holds no lock across the network.
///
/// `work` failing does not drop the connection. A transport failure is already handled where it
/// happens, because [`net::http::Client`] discards a socket it could not read a whole answer from, so
/// what goes back in the slot is always at a request boundary. Everything else that fails - no such
/// file, a range that is not in the sheet - failed after a complete answer, and throwing away a valid
/// access token for it would cost the next call a needless round trip to Google.
pub fn with_google<T>(work: impl FnOnce(&mut Google) -> Result<T, String>) -> Result<T, String> {
    let (generation, taken) = {
        let mut session = mcp::lock(&SESSION, "the Google connection");
        (session.0, session.1.take())
    };
    let mut google = match taken {
        Some(google) => google,
        None => Google::open(credentials()?)?,
    };

    let result = work(&mut google);

    let mut session = mcp::lock(&SESSION, "the Google connection");
    if session.0 == generation && session.1.is_none() {
        session.1 = Some(google);
    }
    result
}

/// What the status card shows. Local facts only: reading it must never wait on Google, because a page
/// reads it on every load and subscribes to it.
pub fn status() -> Value {
    let setup = match setup() {
        Ok(setup) => setup,
        // A settings file that will not parse is worth saying on the card, because every tool will
        // fail with the same message and this is where a person looks first. Nothing is said about the
        // two secrets: `false` for a secret that is really there would send somebody to replace it.
        Err(e) => return json!({ "configured": false, "problem": e }),
    };

    let mut out = json!({
        "configured": setup.complete(),
        "service_account": setup.service_account,
    });
    // A locked keyring is not a missing key. Saying `false` for one that is really there would send
    // somebody to replace a key that works, and a replacement cannot be downloaded twice. So the
    // field is sent only when the keyring answered, and the reason goes in `keyring` when it did not.
    //
    // Nothing is asked before the settings name an account. With nothing set up there is nothing to
    // ask, and a keyring the daemon never had to open is one dialog a person never has to dismiss.
    if !setup.service_account.is_empty() {
        match secret::present(SERVICE, &setup.service_account) {
            Ok(stored) => out["service_key"] = json!(stored),
            Err(e) => out["keyring"] = json!(e),
        }
    }
    out["next"] = json!(next_step(&setup));
    out
}

/// The one thing to do next, in a sentence.
///
/// Setting this up is a few steps across two websites, and a card saying only `configured: false`
/// leaves a person to work out which of them they are on. This names the next one and nothing else,
/// so the page always has an answer to "what now".
fn next_step(setup: &Setup) -> String {
    if setup.service_account.is_empty() {
        return "Make a service account in the Google Cloud console, add a JSON key to it, and give \
                that key to Use a service account below."
            .to_owned();
    }
    format!(
        "Share the Drive folders you want reached with {}, then press Test the connection.",
        setup.service_account
    )
}
