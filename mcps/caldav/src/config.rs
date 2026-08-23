//! The account this backend serves: which server, which user, and the one connection to it.
//!
//! There is one CalDAV account. That is not a limitation working around something - a person has one
//! calendar server, and the calendars on it are what `list_calendars` returns. Mail is the other case,
//! and `mcps/imap` holds several accounts for exactly that reason.
//!
//! The server and the user name are settings, so they live in the config directory; see [`mcp::xdg`].
//! The password is a secret and lives in the keyring, written by the admin door and never read back
//! out; see [`mcp::secret`].
//!
//! One connection is kept, in a slot behind one lock. A calendar call takes the connection out of the
//! slot, releases the lock, does its work, and puts the connection back. The lock is never held across
//! the network, so the admin tools, which only replace the slot, never wait behind a server that is
//! slow to answer. A second call arriving while the slot is empty opens a connection of its own, and
//! one of the two is dropped afterwards. That costs a handshake and a discovery once in a while, for a
//! daemon whose whole traffic is one person clicking around.

use std::sync::Mutex;

use mcp::{Value, json, secret, store, xdg};
use net::http::Url;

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
/// The open connection, kept between calls, and a count of how often the settings it was built from
/// have changed. A connection that was out on a call when the count moved is not put back.
static SESSION: Mutex<(u64, Option<Dav>)> = Mutex::new((0, None));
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
    drop_session();
    Ok(account)
}

/// Forget the account and its password.
pub fn forget() -> Result<(), String> {
    if let Some(account) = account()? {
        secret::clear(SERVICE, &account.user)?;
    }
    store::forget(&xdg::config("caldav")?, FILE)?;
    *mcp::lock(&ACCOUNT, "the calendar account") = Some(None);
    drop_session();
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
    drop_session();
    Ok(())
}

/// The settings the open connection was built from have changed, so it is no longer the right
/// connection. The next call builds a new one, and a call that is out on the old one right now does
/// not put it back.
fn drop_session() {
    let mut session = mcp::lock(&SESSION, "the calendar connection");
    session.0 += 1;
    session.1 = None;
}

/// Run `work` against the server, opening the connection if it is not already open.
///
/// A second calendar call arriving while one runs finds the slot empty and opens a connection of its
/// own; when both finish, the first one back keeps the slot and the other is dropped. That costs a
/// handshake once in a while and holds no lock across the network. A panic inside `work` drops the
/// connection with the stack and poisons nothing.
///
/// `work` failing does not drop the connection. A transport failure is handled where it happens:
/// [`net::http::Client`] discards a socket it could not read a whole answer from, so what is left in
/// the slot is always at a request boundary. Everything else that fails, such as "there is no event",
/// failed after a complete answer, and dropping the discovered calendar home for it would cost the
/// next call a full discovery.
pub fn with_server<T>(work: impl FnOnce(&mut Dav) -> Result<T, String>) -> Result<T, String> {
    let (generation, taken) = {
        let mut session = mcp::lock(&SESSION, "the calendar connection");
        (session.0, session.1.take())
    };
    let mut dav = match taken {
        Some(dav) => dav,
        None => {
            let account = account()?.ok_or(
                "no calendar server is set up yet. Open the CalDAV page in Cockpit and give it the \
                 server address, your user name, and your password.",
            )?;
            let password = secret::lookup(SERVICE, &account.user)?.ok_or_else(|| {
                format!(
                    "there is no password in the keyring for {}. Set one on the CalDAV page in \
                     Cockpit.",
                    account.user
                )
            })?;
            Dav::new(account.url, &account.user, &password)
        }
    };

    let result = work(&mut dav);

    let mut session = mcp::lock(&SESSION, "the calendar connection");
    if session.0 == generation && session.1.is_none() {
        session.1 = Some(dav);
    }
    result
}

/// Whether the five task tools are on the calendar door.
///
/// The lib asks this on every `tools/list` and every `tools/call`, so it answers from memory after the
/// first read. A settings file that will not parse answers `true`, because hiding tools over a broken
/// file would be a worse failure than showing them. Nothing reports the broken file; the next
/// `offer_tasks` writes a whole one.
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
        // fail with the same message and this is where somebody looks first. Nothing is said about
        // the password: without the account id the keyring cannot be asked, and `false` would tell a
        // person to set one they may already have.
        Err(e) => json!({ "configured": false, "tasks": tasks_offered(), "problem": e }),
    }
}
