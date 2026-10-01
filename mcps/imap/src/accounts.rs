//! The mail accounts this daemon knows, and the connection it keeps to each.
//!
//! Several accounts, because a person has several: a private one, a work one, and the old one that
//! still gets the electricity bill. Each is a host, a user name, and a password, and every tool takes
//! an account to work in.
//!
//! What is a setting and what is a secret is decided here and nowhere else. The host, the port, the
//! user name and the preferences are settings, so they live in the config directory; see [`mcp::xdg`].
//! The password is a secret and lives in the keyring, written from the admin door and never read back;
//! see [`mcp::secret`]. Nothing in this file returns a password to a caller, and
//! [`Account::describe`] is what a tool is allowed to say about one.
//!
//! One connection per account, each behind its own lock. Two tools working on two accounts run at the
//! same time; two tools on the same account queue, which they must, because one IMAP connection has
//! one selected folder and interleaving two searches on it would give each the other's answer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use mcp::{Value, json, secret, store, xdg};

use crate::imap::Session;

/// The keyring service every password of this backend is filed under.
pub const SERVICE: &str = "mcp-imap";
const FILE: &str = "accounts.json";

/// One mail account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    /// Stable and never shown to a person: renaming an account must not orphan its password.
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    /// What goes in the `From:` header. The user name is often but not always the address.
    pub address: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    /// Set only when the submission server wants a different name from the IMAP one.
    pub smtp_user: Option<String>,
    /// Set only when the server has no `\Sent` folder to find.
    pub sent_folder: Option<String>,
    pub save_to_sent: bool,
    /// Addresses quietly copied on everything sent from this account.
    pub bcc: Vec<String>,
}

impl Account {
    /// The name the SMTP server signs us in under.
    pub fn smtp_login(&self) -> &str {
        self.smtp_user.as_deref().unwrap_or(&self.user)
    }

    /// What a tool may say about this account. No password, and no way to derive one.
    ///
    /// Each field is named the way `update_account` takes it, so the Cockpit form that picks an
    /// account can start from what it reports without a table in between.
    pub fn describe(&self) -> Value {
        let mut out = json!({
            "account": self.id,
            "name": self.name,
            "address": self.address,
            "host": self.host,
            "port": self.port,
            "smtp_host": self.smtp_host,
            "smtp_port": self.smtp_port,
            "user": self.user,
            "save_to_sent": self.save_to_sent,
            "bcc": self.bcc,
        });
        // A locked keyring is not an account without a password. Saying `password: false` for one
        // would tell a person to set a password they already have. So `password` is sent only when the
        // keyring answered, and `keyring` carries the reason when it did not.
        match secret::present(SERVICE, &self.id) {
            Ok(stored) => out["password"] = json!(stored),
            Err(e) => out["keyring"] = json!(e),
        }
        // A field with no value is left out rather than sent as null, which is the rule everywhere on
        // this wire: a reader then has one thing to test for instead of two.
        for (key, value) in [
            ("sent_folder", &self.sent_folder),
            ("smtp_user", &self.smtp_user),
        ] {
            if let Some(value) = value {
                out[key] = json!(value);
            }
        }
        out
    }

    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "host": self.host,
            "port": self.port,
            "user": self.user,
            "address": self.address,
            "smtp_host": self.smtp_host,
            "smtp_port": self.smtp_port,
            "smtp_user": self.smtp_user,
            "sent_folder": self.sent_folder,
            "save_to_sent": self.save_to_sent,
            "bcc": self.bcc,
        })
    }

    /// Read one account back. Every field that makes the account usable is required: an account
    /// missing its host would fail at connection time with a much less helpful message.
    fn from_json(value: &Value) -> Result<Account, String> {
        let text = |key: &str| -> Result<String, String> {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("a saved account has no `{key}`"))
        };
        let port = |key: &str, fallback: u16| -> u16 {
            value
                .get(key)
                .and_then(Value::as_u64)
                .map_or(fallback, |port| port as u16)
        };
        Ok(Account {
            id: text("id")?,
            name: text("name")?,
            host: text("host")?,
            port: port("port", 993),
            user: text("user")?,
            address: text("address")?,
            smtp_host: text("smtp_host")?,
            smtp_port: port("smtp_port", 587),
            smtp_user: value
                .get("smtp_user")
                .and_then(Value::as_str)
                .map(str::to_owned),
            sent_folder: value
                .get("sent_folder")
                .and_then(Value::as_str)
                .map(str::to_owned),
            save_to_sent: value
                .get("save_to_sent")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            bcc: value
                .get("bcc")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }
}

/// The accounts, once read. `None` means not read yet, not that there are none.
static ACCOUNTS: Mutex<Option<Vec<Account>>> = Mutex::new(None);

/// Every account, in the order they were added.
pub fn all() -> Result<Vec<Account>, String> {
    let mut cached = mcp::lock(&ACCOUNTS, "the mail accounts");
    if let Some(known) = cached.as_ref() {
        return Ok(known.clone());
    }
    let loaded = from_saved(&store::load(&xdg::config("imap")?, FILE)?.unwrap_or(Value::Null))?;
    *cached = Some(loaded.clone());
    Ok(loaded)
}

/// The accounts a saved value names. A file that is not there is no accounts; a file that is there
/// must carry the list, or it is not one this daemon will guess at.
fn from_saved(saved: &Value) -> Result<Vec<Account>, String> {
    if saved.is_null() {
        return Ok(Vec::new());
    }
    saved
        .get("accounts")
        .and_then(Value::as_array)
        .ok_or("the saved accounts file has no `accounts` list")?
        .iter()
        .map(Account::from_json)
        .collect()
}

fn as_saved(accounts: &[Account]) -> Value {
    json!({ "accounts": accounts.iter().map(Account::to_json).collect::<Vec<_>>() })
}

/// Change the accounts, with no other change able to run in between, and put the result in the cache.
///
/// The read, the change, and the write are one act under `mcp::store::update`, so two admin calls
/// that arrive on two request threads both land rather than one overwriting the other.
fn edit<T>(change: impl FnOnce(&mut Vec<Account>) -> Result<T, String>) -> Result<T, String> {
    store::update(&xdg::config("imap")?, FILE, |saved| {
        let mut accounts = from_saved(saved)?;
        let done = change(&mut accounts)?;
        *saved = as_saved(&accounts);
        *mcp::lock(&ACCOUNTS, "the mail accounts") = Some(accounts);
        Ok(done)
    })
}

/// Find the account a tool was pointed at.
///
/// An id or a name both work, because an id is what a tool passes back and a name is what a person
/// says. With exactly one account set up, naming none is allowed: there is no ambiguity to resolve,
/// and it saves a `list_accounts` call before every other call.
pub fn find(named: Option<&str>) -> Result<Account, String> {
    let accounts = all()?;
    match named {
        Some(named) => {
            let named = named.trim();
            accounts
                .iter()
                .find(|account| account.id == named)
                .or_else(|| {
                    accounts
                        .iter()
                        .find(|account| account.name.eq_ignore_ascii_case(named))
                })
                .cloned()
                .ok_or_else(|| {
                    format!(
                        "there is no account `{named}`. The ones set up are: {}",
                        names(&accounts)
                    )
                })
        }
        None if accounts.len() == 1 => Ok(accounts[0].clone()),
        None if accounts.is_empty() => Err(
            "no mail account is set up yet. Open the Mail page in Cockpit and add one.".to_owned(),
        ),
        None => Err(format!(
            "there are several accounts, so `account` is needed. The ones set up are: {}",
            names(&accounts)
        )),
    }
}

fn names(accounts: &[Account]) -> String {
    if accounts.is_empty() {
        return "none".to_owned();
    }
    accounts
        .iter()
        .map(|account| format!("{} ({})", account.name, account.id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Add an account. The password is set separately, so a new account starts unusable and says so.
pub fn add(account: Account) -> Result<Account, String> {
    edit(|accounts| {
        if accounts
            .iter()
            .any(|have| have.name.eq_ignore_ascii_case(&account.name))
        {
            return Err(format!(
                "there is already an account called `{}`",
                account.name
            ));
        }
        accounts.push(account.clone());
        Ok(account.clone())
    })
}

/// Change an account, keeping its id. `change` is given the account to edit.
pub fn update(id: &str, change: impl FnOnce(&mut Account)) -> Result<Account, String> {
    let changed = edit(|accounts| {
        let account = accounts
            .iter_mut()
            .find(|account| account.id == id)
            .ok_or_else(|| format!("there is no account `{id}`"))?;
        change(account);
        Ok(account.clone())
    })?;
    // The open connection was built from the settings that just changed.
    close(id);
    Ok(changed)
}

/// Remove an account, its password, and its connection.
pub fn remove(id: &str) -> Result<Account, String> {
    let gone = edit(|accounts| {
        let at = accounts
            .iter()
            .position(|account| account.id == id)
            .ok_or_else(|| format!("there is no account `{id}`"))?;
        Ok(accounts.remove(at))
    })?;
    close(id);
    // Both keyring entries, because a separate submission password may have been set.
    secret::clear(SERVICE, id)?;
    secret::clear(SERVICE, &smtp_key(id))?;
    Ok(gone)
}

/// The keyring name a separate submission password is filed under.
fn smtp_key(id: &str) -> String {
    format!("{id}+smtp")
}

/// Store a password for an account. `for_smtp` stores one used only when sending.
pub fn set_password(id: &str, password: &str, for_smtp: bool) -> Result<(), String> {
    let account = find(Some(id))?;
    let (key, what) = if for_smtp {
        (smtp_key(&account.id), "submission")
    } else {
        (account.id.clone(), "mail")
    };
    secret::save(
        SERVICE,
        &key,
        &format!(
            "IMAP {what} password for {} at {}",
            account.user, account.host
        ),
        password,
    )?;
    close(&account.id);
    Ok(())
}

/// The password for reading mail.
fn read_password(account: &Account) -> Result<String, String> {
    secret::lookup(SERVICE, &account.id)?.ok_or_else(|| {
        format!(
            "there is no password for `{}` in the keyring. Set one on the Mail page in Cockpit.",
            account.name
        )
    })
}

/// The password for sending, which is the reading one unless a separate one was stored.
pub fn send_password(account: &Account) -> Result<String, String> {
    match secret::lookup(SERVICE, &smtp_key(&account.id))? {
        Some(separate) => Ok(separate),
        None => read_password(account),
    }
}

/// One open connection per account, each behind its own lock.
type Slot = Arc<Mutex<Option<Session>>>;
static POOL: Mutex<Option<HashMap<String, Slot>>> = Mutex::new(None);

/// The slot for one account, made if it is not there.
///
/// The map's own lock is held only long enough to hand back the account's slot, so a long call on one
/// account never blocks a call on another.
fn slot(id: &str) -> Slot {
    let mut pool = mcp::lock(&POOL, "the mail connections");
    pool.get_or_insert_with(HashMap::new)
        .entry(id.to_owned())
        .or_default()
        .clone()
}

/// Drop the connection to an account, so the next call opens a new one.
pub fn close(id: &str) {
    *slot(id)
        .lock()
        .unwrap_or_else(|_| mcp::poisoned("a mail connection")) = None;
}

/// Run `work` against an account's server, connecting if there is no connection.
///
/// A kept connection is checked with a round trip before it is used, not by asking whether the socket
/// is open. A mail server drops an idle connection after a few minutes and the socket looks fine
/// afterwards, so "the process is running" is not liveness and neither is "the socket exists".
pub fn with_account<T>(
    account: &Account,
    work: impl FnOnce(&mut Session) -> Result<T, String>,
) -> Result<T, String> {
    let slot = slot(&account.id);
    let mut open = slot
        .lock()
        .unwrap_or_else(|_| mcp::poisoned("a mail connection"));

    if let Some(session) = open.as_mut()
        && !session.alive()
    {
        *open = None;
    }
    if open.is_none() {
        let password = read_password(account)?;
        *open = Some(
            Session::connect(&account.host, account.port, &account.user, &password).map_err(
                |e| {
                    format!(
                        "cannot reach `{}` at {}:{}: {e}",
                        account.name, account.host, account.port
                    )
                },
            )?,
        );
    }

    let result = work(open.as_mut().expect("just connected"));
    if result.is_err() {
        // A command that failed part way leaves the connection at an unknown point in a response, and
        // the next command would read the wrong bytes. Dropping it costs one handshake and is the only
        // way to be sure.
        *open = None;
    }
    result
}

/// A new account identifier: short, stable, and readable in a tool argument.
pub fn new_id() -> Result<String, String> {
    use std::io::Read;
    let mut bytes = [0u8; 6];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut bytes))
        .map_err(|e| format!("cannot read random bytes to make an account id: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Guess the submission server from the IMAP one, which is right for nearly every provider.
///
/// `imap.example.org` becomes `smtp.example.org`. A host that does not begin with `imap` is used as
/// it is, because a provider with one host name for both is common too.
pub fn guess_smtp_host(imap_host: &str) -> String {
    if let Some(rest) = imap_host.strip_prefix("imap.") {
        return format!("smtp.{rest}");
    }
    if let Some(rest) = imap_host.strip_prefix("imap-") {
        return format!("smtp-{rest}");
    }
    imap_host.to_owned()
}

/// What the status card shows. Settings only: no connection is opened and no folder is counted, so a
/// page loads at the same speed whether the mail servers are up or not.
pub fn status() -> Value {
    match all() {
        Ok(accounts) => json!({
            "accounts": accounts.iter().map(Account::describe).collect::<Vec<_>>(),
        }),
        Err(e) => json!({ "accounts": [], "problem": e }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(id: &str, name: &str) -> Account {
        Account {
            id: id.to_owned(),
            name: name.to_owned(),
            host: "imap.example.org".to_owned(),
            port: 993,
            user: "me@example.org".to_owned(),
            address: "me@example.org".to_owned(),
            smtp_host: "smtp.example.org".to_owned(),
            smtp_port: 587,
            smtp_user: None,
            sent_folder: None,
            save_to_sent: true,
            bcc: Vec::new(),
        }
    }

    /// An account must survive being written and read, or an upgrade loses somebody's settings.
    #[test]
    fn an_account_survives_being_written_and_read() {
        let original = Account {
            smtp_user: Some("other@example.org".to_owned()),
            sent_folder: Some("Gesendet".to_owned()),
            save_to_sent: false,
            bcc: vec!["archive@example.org".to_owned()],
            ..account("abc123", "Work")
        };
        let again = Account::from_json(&original.to_json()).expect("read back");
        assert_eq!(again, original);
    }

    /// A saved account missing something it needs is an error rather than a default, because an
    /// account with a guessed host fails later and much less clearly.
    #[test]
    fn an_incomplete_saved_account_is_refused_by_name() {
        let missing = json!({ "id": "abc", "name": "Work", "user": "me", "address": "me@x.org" });
        let failed = Account::from_json(&missing).unwrap_err();
        assert!(failed.contains("host"), "{failed}");
    }

    /// A port left out takes the usual value, which is the one thing worth defaulting: it is the same
    /// for every provider and getting it wrong is obvious immediately.
    #[test]
    fn a_missing_port_takes_the_usual_one() {
        let without = json!({
            "id": "a", "name": "n", "host": "imap.x.org", "user": "u", "address": "a@x.org",
            "smtp_host": "smtp.x.org",
        });
        let account = Account::from_json(&without).expect("read back");
        assert_eq!((account.port, account.smtp_port), (993, 587));
        assert!(
            account.save_to_sent,
            "saving a copy of what you send is the useful default"
        );
    }

    #[test]
    fn the_submission_host_is_guessed_from_the_reading_one() {
        assert_eq!(guess_smtp_host("imap.example.org"), "smtp.example.org");
        assert_eq!(
            guess_smtp_host("imap-mail.outlook.com"),
            "smtp-mail.outlook.com"
        );
        assert_eq!(guess_smtp_host("mail.example.org"), "mail.example.org");
    }

    #[test]
    fn the_submission_login_falls_back_to_the_reading_one() {
        let mut account = account("a", "n");
        assert_eq!(account.smtp_login(), "me@example.org");
        account.smtp_user = Some("other".to_owned());
        assert_eq!(account.smtp_login(), "other");
    }

    /// What a tool may say about an account. A password must not be in it in any form.
    #[test]
    fn describing_an_account_never_includes_a_password() {
        let described = account("abc123", "Work").describe();
        let text = described.to_string();
        assert!(text.contains("abc123"));
        // Each setting under the name `update_account` takes it, so a form can start from it.
        assert_eq!(described["host"], "imap.example.org");
        assert_eq!(described["port"], 993);
        // The only mention of a password is whether there is one.
        assert!(described["password"].as_bool().is_some(), "{described}");
        assert!(!text.contains("hunter2"), "{text}");
    }

    #[test]
    fn a_new_id_is_short_and_not_the_last_one() {
        let id = new_id().expect("an id");
        assert_eq!(id.len(), 12);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(id, new_id().expect("another"));
    }

    /// A separate submission password is filed under a different name, so storing one cannot overwrite
    /// the password used for reading.
    #[test]
    fn the_submission_password_has_a_key_of_its_own() {
        assert_ne!(smtp_key("abc"), "abc");
        assert_eq!(smtp_key("abc"), "abc+smtp");
    }
}
