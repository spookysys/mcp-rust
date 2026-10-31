//! The Google account this backend acts as, and the one signed-in connection to it.
//!
//! Two things have to be set, and they come from different places. The OAuth client - an id and a
//! secret - says which program is asking, and a person makes it once in the Google Cloud console. The
//! refresh token says whose Drive, and a person authorises it in a browser; see [`crate::authorise`].
//! The token stops working after seven days, so that second half is done again each week, which is
//! why it is one button rather than a procedure.
//!
//! Where each value lives follows the one rule in AGENTS.md: a secret is in the keyring and nothing
//! else is. The client secret and the refresh token are secrets. The client id is not - OAuth sends it
//! in the clear on every request and Google's own documentation calls it public - so it is a setting,
//! and a person can read it off the status card to check they pasted the right one.
//!
//! One connection is kept, in a slot behind one lock, exactly as `mcps/caldav` keeps its own. A call
//! takes it out, releases the lock, does its work, and puts it back, so the lock is never held across
//! the network and the admin tools never wait behind a slow request.

use std::sync::Mutex;

use mcp::{Value, json, secret, store, xdg};

use crate::api::Google;

/// The keyring service every secret of this backend is filed under.
pub const SERVICE: &str = "mcp-gdrive";
/// The settings file, under `$XDG_CONFIG_HOME/mcp-gdrive/`.
const FILE: &str = "account.json";

/// What names the refresh token in the keyring.
///
/// The client secret is filed under the client id, and the refresh token under the same id with this
/// on the end. Both belong to that one client, and suffixing is what AGENTS.md says to do for a second
/// secret of one account rather than inventing a second service.
fn token_account(client_id: &str) -> String {
    format!("{client_id}+token")
}

/// What the settings file holds: which OAuth client this daemon identifies itself as.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Setup {
    pub client_id: String,
}

/// Everything one signed-in connection needs, gathered from the settings and the keyring.
#[derive(Clone)]
pub struct Creds {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
}

/// The settings, once read. `None` means they have not been read yet, not that there are none.
static SETUP: Mutex<Option<Setup>> = Mutex::new(None);
/// The open connection, and a count of how often the settings behind it have changed. A connection
/// that was out on a call when the count moved is not put back.
static SESSION: Mutex<(u64, Option<Google>)> = Mutex::new((0, None));

/// Which OAuth client is set up, if any.
///
/// A settings file that exists but does not parse is an error, never an empty default. Reporting "not
/// set up" for a file we could not read would send somebody to paste in credentials they already have.
pub fn setup() -> Result<Setup, String> {
    let mut cached = mcp::lock(&SETUP, "the Google account");
    if let Some(known) = cached.as_ref() {
        return Ok(known.clone());
    }
    let loaded = match store::load(&xdg::config("gdrive")?, FILE)? {
        None => Setup::default(),
        Some(saved) => from_saved(&saved),
    };
    *cached = Some(loaded.clone());
    Ok(loaded)
}

/// The setup a saved value names. A client id the file does not carry is no client at all.
fn from_saved(saved: &Value) -> Setup {
    Setup {
        client_id: saved
            .get("client_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

/// Set the OAuth client: which program Google thinks is asking.
///
/// The secret is filed under the client id, because it belongs to that client and to no other. Under a
/// fixed name, setting up a second client would overwrite the first one's secret while the settings
/// still pointed at an id whose secret had quietly become somebody else's.
pub fn set_client(client_id: &str, client_secret: &str) -> Result<(), String> {
    let client_id = client_id.trim();
    if client_id.is_empty() || client_secret.is_empty() {
        return Err("both the client id and the client secret are needed".to_owned());
    }

    secret::save(
        SERVICE,
        client_id,
        &format!("Google OAuth client secret for {client_id}"),
        client_secret,
    )?;
    let previous = store::update(&xdg::config("gdrive")?, FILE, |saved| {
        let previous = from_saved(saved).client_id;
        *saved = json!({ "client_id": client_id });
        *mcp::lock(&SETUP, "the Google account") = Some(Setup {
            client_id: client_id.to_owned(),
        });
        Ok(previous)
    })?;
    if !previous.is_empty() && previous != client_id {
        // The old client's two secrets go together, so neither is left behind under a name nothing
        // reads any more.
        secret::clear(SERVICE, &previous)?;
        secret::clear(SERVICE, &token_account(&previous))?;
    }
    drop_session();
    Ok(())
}

/// What to say when no OAuth client is set up.
///
/// One wording, used by every tool that needs the account, so an agent gets the same next step
/// whichever call it made. Nothing here can make the client for the person: that is a page in
/// Cockpit, and `authorise` cannot run before it.
pub(crate) fn missing_client() -> String {
    "no OAuth client is set up yet. The Drive page in Cockpit is where a person makes a client of \
     type Desktop app in the Google Cloud console and pastes its id and secret; `authorise` cannot \
     run until then."
        .to_owned()
}

/// The client secret, for the flow that needs it.
pub fn client_secret() -> Result<String, String> {
    let client_id = setup()?.client_id;
    if client_id.is_empty() {
        return Err(missing_client());
    }
    secret::lookup(SERVICE, &client_id)?.ok_or_else(|| {
        "the OAuth client secret is not in the keyring. Set it again with `set_client` on the Drive \
         page in Cockpit."
            .to_owned()
    })
}

/// Store the refresh token a person has just authorised.
pub fn set_refresh_token(token: &str) -> Result<(), String> {
    let client_id = setup()?.client_id;
    if client_id.is_empty() {
        return Err("no OAuth client is set up, so there is nothing to file this under".to_owned());
    }
    secret::save(
        SERVICE,
        &token_account(&client_id),
        "Google refresh token for mcp-gdrive",
        token,
    )?;
    drop_session();
    Ok(())
}

/// Whether a refresh token is stored. Never what it is.
pub fn authorised() -> Result<bool, String> {
    let client_id = setup()?.client_id;
    if client_id.is_empty() {
        return Ok(false);
    }
    secret::present(SERVICE, &token_account(&client_id))
}

/// Forget the client and the token, and delete both secrets from the keyring.
pub fn forget() -> Result<(), String> {
    let client_id = setup()?.client_id;
    if !client_id.is_empty() {
        secret::clear(SERVICE, &client_id)?;
        secret::clear(SERVICE, &token_account(&client_id))?;
    }
    store::forget(&xdg::config("gdrive")?, FILE)?;
    *mcp::lock(&SETUP, "the Google account") = Some(Setup::default());
    drop_session();
    Ok(())
}

/// Everything one connection needs, or a message naming what is missing.
pub fn credentials() -> Result<Creds, String> {
    let setup = setup()?;
    if setup.client_id.is_empty() {
        return Err(missing_client());
    }
    let client_secret = client_secret()?;
    let refresh_token = secret::lookup(SERVICE, &token_account(&setup.client_id))?.ok_or(
        "nobody has authorised this daemon yet. Call `authorise` and open the address it answers \
         with; the person must say yes to Google there. It takes a few seconds.",
    )?;
    Ok(Creds {
        client_id: setup.client_id,
        client_secret,
        refresh_token,
    })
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
/// `work` failing does not drop the connection. A transport failure is handled where it happens,
/// because [`net::http::Client`] discards a socket it could not read a whole answer from, so what goes
/// back in the slot is always at a request boundary. Everything else that fails - no such file, a
/// range that is not in the sheet - failed after a complete answer, and throwing away a valid access
/// token for it would cost the next call a needless round trip.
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
        // A settings file that will not parse is worth saying on the card, because every tool will
        // fail with the same message and this is where a person looks first.
        Err(e) => return json!({ "configured": false, "problem": e }),
        Ok(setup) => setup,
    };

    let mut out = json!({
        "client_id": setup.client_id,
        "authorising": crate::authorise::in_progress(),
    });
    // A locked keyring is not a missing secret. Saying `false` for one that is really there would
    // send somebody to replace something that works, so each field is sent only when the keyring
    // answered, and the reason goes in `keyring` when it did not. Nothing is asked before the
    // settings name a client: with nothing set up there is nothing to ask, and a keyring the daemon
    // never had to open is one dialog a person never has to dismiss.
    let mut ready = false;
    if !setup.client_id.is_empty() {
        match secret::present(SERVICE, &setup.client_id) {
            Ok(stored) => out["client_secret"] = json!(stored),
            Err(e) => out["keyring"] = json!(e),
        }
        match authorised() {
            Ok(stored) => {
                out["authorised"] = json!(stored);
                ready = stored;
            }
            Err(e) => out["keyring"] = json!(e),
        }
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
    if setup.client_id.is_empty() {
        return "Make an OAuth client of type Desktop app in the Google Cloud console, and paste its \
                id and secret into Set the OAuth client below."
            .to_owned();
    }
    if !ready {
        return "Press Authorise, then say yes to Google in the tab that opens.".to_owned();
    }
    "Set up. Google stops accepting the token after seven days, and there is no way round that; when \
     it does, press Authorise again."
        .to_owned()
}
