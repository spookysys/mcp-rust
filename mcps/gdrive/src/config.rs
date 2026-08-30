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

use std::sync::Mutex;

use mcp::{Value, json, secret, store, xdg};

use crate::api::Google;

/// The keyring service every secret of this backend is filed under.
pub const SERVICE: &str = "mcp-gdrive";
/// The settings file, under `$XDG_CONFIG_HOME/mcp-gdrive/`.
const FILE: &str = "account.json";

/// What the settings file holds. A field is empty while a person is part way through setup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Setup {
    pub client_id: String,
    /// A person's Google account, written as its mail address. It also names the refresh token in the
    /// keyring.
    pub account: String,
    /// A service account, written as its address. It names that account's key in the keyring.
    pub service_account: String,
}

impl Setup {
    /// True when there is enough to try Google with. It does not say the keyring has the secrets, and
    /// it does not say Google still accepts them; `test_connection` is the call that says that.
    pub fn complete(&self) -> bool {
        !self.service_account.is_empty() || (!self.client_id.is_empty() && !self.account.is_empty())
    }
}

/// Everything one signed-in connection needs, gathered from the settings and the keyring.
///
/// Two kinds, because Google offers two and they are not interchangeable. See [`crate::oauth`] for
/// what each reaches and what each costs to keep working.
#[derive(Clone)]
pub enum Creds {
    /// A person's own account. The address is not here: it names the refresh token in the keyring and
    /// it is on the status card, but signing in does not use it, because Google works out whose token
    /// this is on its own.
    User {
        client_id: String,
        client_secret: String,
        refresh_token: String,
    },
    /// A service account, which nobody has to re-authorise.
    Service { email: String, key: String },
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
            client_id: text(&saved, "client_id"),
            account: text(&saved, "account"),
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
        &json!({
            "client_id": setup.client_id,
            "account": setup.account,
            "service_account": setup.service_account,
        }),
    )?;
    *mcp::lock(&SETUP, "the Google account") = Some(setup);
    drop_session();
    Ok(())
}

/// Set the OAuth client: which program Google thinks is asking.
///
/// The secret is filed in the keyring under the client id, because it belongs to that client and to no
/// other. Under a fixed name instead, setting up a second client would overwrite the first one's
/// secret, and the settings would still point at an id whose secret had quietly become somebody
/// else's.
pub fn set_client(client_id: &str, client_secret: &str) -> Result<(), String> {
    let client_id = client_id.trim();
    if client_id.is_empty() || client_secret.is_empty() {
        return Err("both the client id and the client secret are needed".to_owned());
    }
    let previous = setup()?.client_id;
    if !previous.is_empty() && previous != client_id {
        secret::clear(SERVICE, &previous)?;
    }
    secret::save(
        SERVICE,
        client_id,
        &format!("Google OAuth client secret for {client_id}"),
        client_secret,
    )?;
    save(|setup| setup.client_id = client_id.to_owned())
}

/// Set the account and the refresh token this daemon acts with.
pub fn set_account(account: &str, refresh_token: &str) -> Result<(), String> {
    let account = account.trim();
    if account.is_empty() || refresh_token.is_empty() {
        return Err("both the account and the refresh token are needed".to_owned());
    }
    // The old account's token is removed first. Leaving it behind would keep a working credential in
    // the keyring under a name nothing reads any more, which is the quiet kind of leftover.
    let previous = setup()?.account;
    if !previous.is_empty() && previous != account {
        secret::clear(SERVICE, &previous)?;
    }
    secret::save(
        SERVICE,
        account,
        &format!("Google refresh token for {account}"),
        refresh_token,
    )?;
    save(|setup| setup.account = account.to_owned())
}

/// Forget the account and the client, and delete both secrets from the keyring.
pub fn forget() -> Result<(), String> {
    let setup = setup()?;
    if !setup.account.is_empty() {
        secret::clear(SERVICE, &setup.account)?;
    }
    if !setup.client_id.is_empty() {
        secret::clear(SERVICE, &setup.client_id)?;
    }
    if !setup.service_account.is_empty() {
        secret::clear(SERVICE, &setup.service_account)?;
    }
    store::forget(&xdg::config("gdrive")?, FILE)?;
    *mcp::lock(&SETUP, "the Google account") = Some(Setup::default());
    drop_session();
    Ok(())
}

/// Everything one connection needs, or a message naming the piece that is missing.
///
/// A service account wins when both are set up. It is the one that keeps working without anybody
/// coming back to it, so a person who has gone to the trouble of setting one up meant to use it.
pub fn credentials() -> Result<Creds, String> {
    let setup = setup()?;
    if !setup.service_account.is_empty() {
        let key = secret::lookup(SERVICE, &setup.service_account)?.ok_or_else(|| {
            format!(
                "there is no key in the keyring for the service account {}. Set it again with \
                 `set_service_account` on the Drive page in Cockpit.",
                setup.service_account
            )
        })?;
        return Ok(Creds::Service {
            email: setup.service_account,
            key,
        });
    }
    if !setup.complete() {
        return Err("no Google account is set up yet. Open the Drive page in Cockpit. A service \
                    account is the one that keeps working: give it the key file with \
                    `set_service_account`, and share the folders you want reached with its address. \
                    The other way is your own account, which needs the OAuth client and a refresh \
                    token, and which Google expires every seven days for a Drive scope."
            .to_owned());
    }
    let client_secret = secret::lookup(SERVICE, &setup.client_id)?.ok_or(
        "the OAuth client secret is not in the keyring. Set it again with `set_client` on the Drive \
         page in Cockpit.",
    )?;
    let refresh_token = secret::lookup(SERVICE, &setup.account)?.ok_or_else(|| {
        format!(
            "there is no refresh token in the keyring for {}. Set it with `set_account` on the Drive \
             page in Cockpit.",
            setup.account
        )
    })?;
    Ok(Creds::User {
        client_id: setup.client_id,
        client_secret,
        refresh_token,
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
        "account": setup.account,
        "client_id": setup.client_id,
        "service_account": setup.service_account,
        // Which of the two ways this daemon reaches Google, so a person reading the card knows
        // whether they should expect to be asked for a token again in a week.
        "acting_as": if setup.service_account.is_empty() { "the person's own account" } else { "a service account" },
    });
    // A locked keyring is not a missing secret. Saying `false` for one would tell a person to paste in
    // a refresh token they already have, and the one they pasted would replace a working one. So each
    // field is sent only when the keyring answered, and the reason goes in `keyring` when it did not.
    //
    // Neither secret is asked about before the settings name it. With nothing set up there is nothing
    // to ask, and a keyring the daemon never had to open is one dialog a person never has to dismiss.
    if !setup.client_id.is_empty() {
        match secret::present(SERVICE, &setup.client_id) {
            Ok(stored) => out["client_secret"] = json!(stored),
            Err(e) => out["keyring"] = json!(e),
        }
    }
    if !setup.service_account.is_empty() {
        match secret::present(SERVICE, &setup.service_account) {
            Ok(stored) => out["service_key"] = json!(stored),
            Err(e) => out["keyring"] = json!(e),
        }
    }
    if !setup.account.is_empty() {
        match secret::present(SERVICE, &setup.account) {
            Ok(stored) => out["refresh_token"] = json!(stored),
            Err(e) => out["keyring"] = json!(e),
        }
    }
    out["next"] = json!(next_step(&setup));
    out
}

/// The one thing to do next, in a sentence.
///
/// Setting this up is half a dozen steps across two websites, and a card saying only
/// `configured: false` leaves a person to work out which of them they are on. This names the next one
/// and nothing else, so the page always has an answer to "what now".
fn next_step(setup: &Setup) -> String {
    if !setup.service_account.is_empty() {
        return format!(
            "Share the Drive folders you want reached with {}, then press Test the connection.",
            setup.service_account
        );
    }
    if setup.client_id.is_empty() && setup.account.is_empty() {
        return "Make a service account in the Google Cloud console, add a JSON key to it, and give \
                that key to Use a service account below. It is the way that never expires."
            .to_owned();
    }
    if setup.client_id.is_empty() {
        return "Set the OAuth client, or better, switch to a service account, which does not expire."
            .to_owned();
    }
    if setup.account.is_empty() {
        return "Set the account and its refresh token, or better, switch to a service account, \
                which does not expire."
            .to_owned();
    }
    "Press Test the connection. This is your own account, so Google stops accepting it after seven \
     days; a service account does not expire."
        .to_owned()
}
