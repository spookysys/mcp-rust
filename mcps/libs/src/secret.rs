//! The one way a backend here gets a password: the login keyring, through `secret-tool`.
//!
//! A password is written once, from the Cockpit page, and after that it only ever moves in one
//! direction. [`save`] puts one in the keyring, [`lookup`] hands it to the code that opens a
//! connection, and nothing returns one to a caller. A tool may report [`present`] - whether there is a
//! password at all - and that is the whole of what a caller can learn.
//!
//! `secret-tool` rather than a keyring crate: it is the libsecret command line, it ships with the
//! desktop, and it costs no dependency. The alternative measured 37 crates and pulled in `syn`, which
//! this workspace does not build.
//!
//! A password never appears in a command line, because `/proc` makes an argument list readable to
//! every process of this user. `secret-tool store` reads it from standard input, which is why [`save`]
//! writes to a pipe instead of passing a flag.

use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};

/// Passwords already looked up, so a daemon that sends a hundred mails does not ask the keyring a
/// hundred times.
///
/// The cache is also what carries the daemon past a keyring that locks while it runs: the first lookup
/// after login succeeds, and every one after it is answered from here. It is cleared for one account
/// when that account's password is written or removed.
static CACHED: Mutex<Option<HashMap<(String, String), String>>> = Mutex::new(None);

fn cached() -> MutexGuard<'static, Option<HashMap<(String, String), String>>> {
    // Not `mcp::lock`, which aborts on poison. A poisoned cache here is recoverable in a way backend
    // state is not: clearing it costs one keyring round trip and nothing else, so it is cleared and the
    // daemon carries on.
    CACHED.lock().unwrap_or_else(|poisoned| {
        let mut guard = poisoned.into_inner();
        *guard = None;
        guard
    })
}

/// Both attributes `secret-tool` is given, as one key for the cache. The pair stays a pair: joining
/// them into one string would need a separator, and there is no byte a keyring attribute cannot hold.
fn key(service: &str, account: &str) -> (String, String) {
    (service.to_owned(), account.to_owned())
}

/// Save a password into the keyring, replacing any password held under the same two attributes.
///
/// `save`, matching [`crate::store::save`], because persisting a thing is one act whichever place it
/// goes. The command underneath is `secret-tool store`; the doc says so and the name does not have to.
///
/// `service` is `mcp-<backend>` and `account` names which account within it, so two mail accounts at
/// the same provider never overwrite each other. `label` is what the keyring shows a person in
/// Seahorse, so write it as a sentence: "IMAP password for work@example.org".
pub fn save(service: &str, account: &str, label: &str, password: &str) -> Result<(), String> {
    if password.is_empty() {
        return Err("an empty password is not a password; use `forget` to remove one".to_owned());
    }

    let mut child = tool()
        .args([
            "store", "--label", label, "service", service, "account", account,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(spawn_failed)?;

    child
        .stdin
        .take()
        .expect("stdin was piped")
        .write_all(password.as_bytes())
        .map_err(|e| format!("cannot hand the password to secret-tool: {e}"))?;

    let out = child
        .wait_with_output()
        .map_err(|e| format!("secret-tool did not finish: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "the keyring refused to store the password: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    if let Some(cache) = cached().as_mut() {
        cache.insert(key(service, account), password.to_owned());
    }
    Ok(())
}

/// Read a password, from the cache if it is there and from the keyring otherwise.
///
/// `Ok(None)` means the keyring holds no password under these attributes, which is an ordinary state:
/// an account that has been added but not given a password yet. An `Err` means the keyring could not
/// be asked at all, which is usually a locked keyring, and the message says so.
pub fn lookup(service: &str, account: &str) -> Result<Option<String>, String> {
    if let Some(found) = cached()
        .as_ref()
        .and_then(|c| c.get(&key(service, account)))
    {
        return Ok(Some(found.clone()));
    }

    let out = tool()
        .args(["lookup", "service", service, "account", account])
        .output()
        .map_err(spawn_failed)?;

    if !out.status.success() {
        // `secret-tool lookup` exits non-zero and says nothing when there is simply no such secret.
        // Anything it does say is a real failure - a locked keyring, no session bus - and is worth
        // repeating, because the person reading it is the one who can unlock the keyring.
        let said = String::from_utf8_lossy(&out.stderr);
        let said = said.trim();
        if said.is_empty() {
            return Ok(None);
        }
        return Err(format!(
            "cannot read the password for {account} from the keyring: {said}. If the keyring is \
             locked, unlock it and try again."
        ));
    }

    // A password is the bytes up to the trailing newline the tool adds; a password may itself end in
    // spaces, so only the one newline comes off.
    let mut password = String::from_utf8_lossy(&out.stdout).into_owned();
    if password.ends_with('\n') {
        password.pop();
    }
    if password.is_empty() {
        return Ok(None);
    }

    cached()
        .get_or_insert_with(HashMap::new)
        .insert(key(service, account), password.clone());
    Ok(Some(password))
}

/// Read a password from the keyring itself, past the cache.
///
/// This is for a value that another process may have changed since this one read it, such as an
/// OAuth token that one of several `mcp-remote` processes refreshed. The answer replaces the cached
/// one, so a later [`lookup`] sees it too.
pub fn reread(service: &str, account: &str) -> Result<Option<String>, String> {
    if let Some(cache) = cached().as_mut() {
        cache.remove(&key(service, account));
    }
    lookup(service, account)
}

/// Whether a password is stored, without producing it. This is what a status card and a tool may say.
///
/// `Err` means the keyring could not be asked at all, which is usually a locked one, and it is not the
/// same answer as `Ok(false)`. Reporting a locked keyring as "no password" tells a person to set one
/// they already have, and the one they set replaces a working password with whatever they remember. So
/// the two stay apart here, and a caller says which it is.
pub fn present(service: &str, account: &str) -> Result<bool, String> {
    lookup(service, account).map(|found| found.is_some())
}

/// Remove a password from the keyring and from the cache.
///
/// Removing one that is not there succeeds: the caller asked for it to be gone, and it is gone.
pub fn clear(service: &str, account: &str) -> Result<(), String> {
    let out = tool()
        .args(["clear", "service", service, "account", account])
        .output()
        .map_err(spawn_failed)?;

    if let Some(cache) = cached().as_mut() {
        cache.remove(&key(service, account));
    }

    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        let said = said.trim();
        if !said.is_empty() {
            return Err(format!(
                "the keyring refused to remove the password: {said}"
            ));
        }
    }
    Ok(())
}

/// A `secret-tool` command with a session bus address it can use.
///
/// The keyring is reached over the session bus. A daemon started by socket activation usually inherits
/// `DBUS_SESSION_BUS_ADDRESS`, but not always, and without it `secret-tool` tries to start a bus of its
/// own and fails against a keyring that is already open on the real one. `$XDG_RUNTIME_DIR/bus` is
/// where the session bus is, and `$XDG_RUNTIME_DIR` is a variable this daemon is certain to have,
/// because it is where its own sockets live.
fn tool() -> Command {
    let mut command = Command::new("secret-tool");
    // Not having the runtime directory is not an error here: without it there is simply no bus to
    // point at, and `secret-tool` is left to work it out or fail with its own message.
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
        && let Ok(runtime) = crate::xdg::runtime()
    {
        let bus = runtime.join("bus");
        if bus.exists() {
            command.env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", bus.display()),
            );
        }
    }
    command
}

fn spawn_failed(e: std::io::Error) -> String {
    format!(
        "cannot run secret-tool: {e}. It comes with libsecret; on Fedora that is the libsecret \
         package. Every password this daemon uses lives in the login keyring, so nothing can connect \
         without it."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The attributes are what tell two accounts apart, so a key that ignored either one would hand the
    /// wrong password to the wrong server.
    #[test]
    fn two_accounts_at_one_service_have_different_keys() {
        assert_ne!(key("mcp-imap", "work"), key("mcp-imap", "home"));
        assert_ne!(key("mcp-imap", "work"), key("mcp-caldav", "work"));
    }

    /// No pair of attributes can collide with another pair by running together. An earlier version
    /// joined them with a NUL and this failed, because a Rust string can hold a NUL too.
    #[test]
    fn two_attributes_cannot_run_together_into_one_key() {
        assert_ne!(key("a", "b\u{0}c"), key("a\u{0}b", "c"));
        assert_ne!(key("ab", "c"), key("a", "bc"));
    }

    /// An account with no password and a keyring that cannot be asked are two different answers.
    /// Folding the second into the first told a person to set a password they already had, and the one
    /// they set would replace a working password with whatever they remembered.
    #[test]
    fn no_password_is_told_from_a_keyring_that_could_not_be_asked() {
        match present("mcp-test", "nobody-has-an-account-by-this-name") {
            Ok(stored) => assert!(!stored, "a password appeared for an account that has none"),
            // No reachable keyring on this machine, which is the other answer, and it has to say why.
            Err(said) => assert!(!said.is_empty(), "an error with nothing to tell the person"),
        }
    }

    #[test]
    fn an_empty_password_is_refused_rather_than_stored() {
        assert!(save("mcp-test", "nobody", "test", "").is_err());
    }
}
