//! The account this backend serves: which server, which user, and the one connection to it.
//!
//! There is one CalDAV account. That is not a limitation working around something - a person has one
//! calendar server, and the calendars on it are what `list_calendars` returns. Mail is the other case,
//! and `mcps/imap` holds several accounts for exactly that reason.
//!
//! The server and the user name are settings, so they live in the config directory; see [`net::xdg`].
//! The password is a secret and lives in the keyring, written by the admin door and never read back
//! out; see [`net::secret`].
//!
//! One connection is kept, behind one lock. Every calendar request therefore waits for the one before
//! it. That is right rather than a compromise: HTTP/1.1 answers one request per connection at a time,
//! and a second connection would mean a second TLS handshake and a second discovery for a daemon whose
//! whole traffic is one person clicking around.

use std::sync::Mutex;

use mcp::{Value, json};
use net::http::Url;
use net::{secret, store, xdg};

use crate::dav::Dav;

/// The keyring service every password of this backend is filed under.
pub const SERVICE: &str = "mcp-caldav";
/// The settings file, under `$XDG_CONFIG_HOME/mcp-caldav/`.
const FILE: &str = "account.json";
/// Which groups of tools this backend offers. Kept apart from the account on purpose: it is a
/// preference about this daemon, not about the server, so forgetting the server must not reset it.
const TOOLS_FILE: &str = "tools.json";

/// Which server, and who we are on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub url: Url,
    pub user: String,
}

/// The settings, once read. `None` means they have not been read yet, not that there are none.
static ACCOUNT: Mutex<Option<Option<Account>>> = Mutex::new(None);
/// The open connection, kept between calls.
static SESSION: Mutex<Option<Dav>> = Mutex::new(None);
/// Whether the task tools are offered, once read.
static TASKS: Mutex<Option<bool>> = Mutex::new(None);

/// The configured account, or `None` when the admin page has not set one up yet.
///
/// A settings file that exists but does not parse is an error, never an empty default. Losing the
/// server address silently and reporting "not configured" would send somebody to set it up again.
pub fn account() -> Result<Option<Account>, String> {
    let mut cached = mcp::lock(&ACCOUNT, "the calendar account");
    if let Some(known) = cached.as_ref() {
        return Ok(known.clone());
    }

    let loaded = match store::load(&xdg::config("caldav")?, FILE)? {
        None => None,
        Some(saved) => {
            let url = saved
                .get("url")
                .and_then(Value::as_str)
                .ok_or("the saved account names no server URL")?;
            let user = saved
                .get("user")
                .and_then(Value::as_str)
                .ok_or("the saved account names no user")?;
            Some(Account {
                url: Url::parse(url)?,
                user: user.to_owned(),
            })
        }
    };
    *cached = Some(loaded.clone());
    Ok(loaded)
}

/// Write the server and the user. The password is written separately, and is not touched here.
pub fn set_account(url: &str, user: &str) -> Result<Account, String> {
    let url = Url::parse(url)?;
    let user = user.trim();
    if user.is_empty() {
        return Err("the user name cannot be empty".to_owned());
    }

    store::save(
        &xdg::config("caldav")?,
        FILE,
        &json!({ "url": url.text(), "user": user }),
    )?;
    let account = Account {
        url,
        user: user.to_owned(),
    };
    *mcp::lock(&ACCOUNT, "the calendar account") = Some(Some(account.clone()));
    // The settings the open connection was built from have changed, so it is no longer the right
    // connection. Dropping it makes the next call build a new one.
    *mcp::lock(&SESSION, "the calendar connection") = None;
    Ok(account)
}

/// Forget the account and its password.
pub fn forget() -> Result<(), String> {
    if let Some(account) = account()? {
        secret::clear(SERVICE, &account.user)?;
    }
    store::forget(&xdg::config("caldav")?, FILE)?;
    *mcp::lock(&ACCOUNT, "the calendar account") = Some(None);
    *mcp::lock(&SESSION, "the calendar connection") = None;
    Ok(())
}

/// Store the password for the configured account.
pub fn set_password(password: &str) -> Result<(), String> {
    let account = account()?.ok_or("set the server and the user first")?;
    secret::save(
        SERVICE,
        &account.user,
        &format!(
            "CalDAV password for {} at {}",
            account.user, account.url.host
        ),
        password,
    )?;
    // The next call must use the new password, not the one the open connection was built with.
    *mcp::lock(&SESSION, "the calendar connection") = None;
    Ok(())
}

/// Run `work` against the server, opening the connection if it is not already open.
///
/// The connection is held for the whole of `work`, so two calendar calls never interleave on it. It is
/// dropped when `work` fails, because a failure part way through a request leaves the connection at an
/// unknown point in a response and the next request would read the wrong bytes.
pub fn with_server<T>(work: impl FnOnce(&mut Dav) -> Result<T, String>) -> Result<T, String> {
    let mut session = mcp::lock(&SESSION, "the calendar connection");
    if session.is_none() {
        let account = account()?.ok_or(
            "no calendar server is set up yet. Open the CalDAV page in Cockpit and give it the \
             server address, your user name, and your password.",
        )?;
        let password = secret::lookup(SERVICE, &account.user)?.ok_or_else(|| {
            format!(
                "there is no password in the keyring for {}. Set one on the CalDAV page in Cockpit.",
                account.user
            )
        })?;
        *session = Some(Dav::new(account.url, &account.user, &password));
    }

    let result = work(session.as_mut().expect("just opened"));
    if result.is_err() {
        *session = None;
    }
    result
}

/// Whether the five task tools are on the calendar door.
///
/// The lib asks this on every `tools/list` and every `tools/call`, so it answers from memory after the
/// first read. A settings file that will not parse answers `true`: hiding tools because a file is
/// broken would be a worse failure than showing them, and the status card reports the problem.
pub fn tasks_offered() -> bool {
    let mut cached = mcp::lock(&TASKS, "the tool settings");
    if let Some(known) = *cached {
        return known;
    }
    let offered = xdg::config("caldav")
        .and_then(|dir| store::load(&dir, TOOLS_FILE))
        .ok()
        .flatten()
        .and_then(|saved| saved.get("tasks").and_then(Value::as_bool))
        .unwrap_or(true);
    *cached = Some(offered);
    offered
}

/// Offer the task tools, or stop offering them.
pub fn set_tasks(offered: bool) -> Result<(), String> {
    store::save(
        &xdg::config("caldav")?,
        TOOLS_FILE,
        &json!({ "tasks": offered }),
    )?;
    *mcp::lock(&TASKS, "the tool settings") = Some(offered);
    Ok(())
}

/// What the status card shows. Local facts only: reading it must never wait on the network, because a
/// page refreshes it on every load and subscribes to it.
pub fn status() -> Value {
    match account() {
        Ok(Some(account)) => {
            let mut out = json!({
                "configured": true,
                "tasks": tasks_offered(),
                "server": account.url.text(),
                "user": account.user,
            });
            // A locked keyring is not an account without a password. Saying `password: false` for one
            // would tell a person to set a password they already have, and the one they set would
            // replace a working password. So `password` is sent only when the keyring answered.
            match secret::present(SERVICE, &account.user) {
                Ok(stored) => out["password"] = json!(stored),
                Err(e) => out["keyring"] = json!(e),
            }
            out
        }
        // No server and no user, rather than two nulls: a field with no value is left out everywhere
        // on this wire, and `configured` is the one field a page has to read either way.
        Ok(None) => json!({ "configured": false, "password": false, "tasks": tasks_offered() }),
        // A settings file that will not parse is worth saying on the card, because the tools will all
        // fail with the same message and this is where somebody looks first.
        Err(e) => {
            json!({ "configured": false, "password": false, "tasks": tasks_offered(), "problem": e })
        }
    }
}
