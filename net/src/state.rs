//! Where a backend keeps the settings it was given, and how it writes them without ever leaving half a
//! file behind.
//!
//! `state` and not `config`, because these are the settings the daemon changes while it runs - the
//! accounts somebody added on the Cockpit page. `$XDG_STATE_HOME` is the directory for exactly that.
//!
//! This is not the `env` file. That one a person edits, systemd reads at start, and nothing writes.
//! This is the daemon's own: the mail accounts and the calendar server that were added through the
//! Cockpit page, which the daemon must be able to change while it runs. So it lives under
//! `$XDG_STATE_HOME/mcp-<name>/`, which is the directory for state a program manages itself.
//!
//! No password is ever in here. Those are in the keyring; see [`crate::secret`].
//!
//! Two rules the reads and writes follow, both from things that have broken before:
//!
//! - A write is atomic. The new text goes to a temporary file in the same directory, is flushed to the
//!   disk, and is then renamed over the old one. A reader either sees the whole old file or the whole
//!   new one, and a machine that loses power mid-write loses the change, not the accounts.
//! - A read validates. A file that exists but does not parse is an error that names the file, never an
//!   empty default that silently loses every account you had.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The directory this backend's state lives in. It is created by the first [`save`], not by asking.
pub fn dir(name: &str) -> Result<PathBuf, String> {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(state) if !state.is_empty() => PathBuf::from(state),
        _ => std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .ok_or("neither XDG_STATE_HOME nor HOME is set, so there is nowhere to keep settings")?
            .join(".local/state"),
    };
    Ok(base.join(format!("mcp-{name}")))
}

/// Read one state file.
///
/// `Ok(None)` means there is no such file yet, which is how a backend starts on a new machine. An
/// `Err` means there is a file and it could not be read or does not parse, and the caller must refuse
/// to act rather than treat it as empty.
pub fn load(name: &str, file: &str) -> Result<Option<Value>, String> {
    load_in(&dir(name)?, file)
}

/// Write one state file, atomically, at `0600`.
pub fn save(name: &str, file: &str, value: &Value) -> Result<(), String> {
    save_in(&dir(name)?, file, value)
}

/// Remove one state file. Removing one that is not there succeeds: the caller asked for it to be
/// gone, and it is gone.
pub fn forget(name: &str, file: &str) -> Result<(), String> {
    let path = dir(name)?.join(file);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
    }
}

/// [`load`], against a directory already chosen. The public call resolves the directory; this does the
/// reading, so the reading can be tested without an environment variable.
fn load_in(dir: &Path, file: &str) -> Result<Option<Value>, String> {
    let path = dir.join(file);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    serde_json::from_str(&text).map(Some).map_err(|e| {
        format!(
            "{} is not valid JSON: {e}. Fix or remove it; this daemon will not guess what was in it.",
            path.display()
        )
    })
}

/// [`save`], against a directory already chosen.
fn save_in(dir: &Path, file: &str, value: &Value) -> Result<(), String> {
    // `0700`, because the file names the servers you have accounts on and the addresses you use. That
    // is not a secret in the keyring sense, and it is nobody else's business either.
    fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));

    let path = dir.join(file);
    // The temporary file is in the same directory, because `rename` is only atomic within a filesystem
    // and `/tmp` may be another one.
    let temporary = dir.join(format!("{file}.new"));

    let text = serde_json::to_string_pretty(value)
        .map_err(|e| format!("cannot write {file} as JSON: {e}"))?;

    let write = || -> std::io::Result<()> {
        let mut handle = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        handle.write_all(text.as_bytes())?;
        handle.write_all(b"\n")?;
        // Rename makes the new file visible whether or not its contents have reached the disk. Without
        // this flush, a power cut just after the rename leaves a file that exists and is empty, which
        // is the one shape `load` cannot tell from a real file.
        handle.sync_all()
    };
    write().map_err(|e| format!("cannot write {}: {e}", temporary.display()))?;

    fs::rename(&temporary, &path).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        format!("cannot put {} in place: {e}", path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A directory of this test's own. Nothing here touches the environment, so the tests can run
    /// beside each other and beside the developer's real state.
    fn alone(test: &str) -> PathBuf {
        std::env::temp_dir().join(format!("mcp-store-{}-{test}", std::process::id()))
    }

    #[test]
    fn a_missing_file_is_not_an_error() {
        assert_eq!(
            load_in(&alone("missing"), "accounts.json").expect("no file"),
            None
        );
    }

    #[test]
    fn what_is_saved_is_what_is_loaded() {
        let dir = alone("round-trip");
        let accounts = json!({ "accounts": [{ "id": "work", "host": "imap.example.org" }] });
        save_in(&dir, "accounts.json", &accounts).expect("a save");
        assert_eq!(
            load_in(&dir, "accounts.json").expect("a load"),
            Some(accounts)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The failure this whole module is shaped around: a file that exists but is not whole. It must be
    /// an error that names the file, never an empty default that loses the accounts.
    #[test]
    fn a_truncated_file_is_an_error_and_not_an_empty_default() {
        let dir = alone("truncated");
        save_in(&dir, "accounts.json", &json!({ "accounts": [] })).expect("a save");
        fs::write(dir.join("accounts.json"), "{ \"accounts\": [{ \"id\": \"wo")
            .expect("a truncation");

        let failed = load_in(&dir, "accounts.json").unwrap_err();
        assert!(failed.contains("accounts.json"), "{failed}");
        assert!(failed.contains("not valid JSON"), "{failed}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_state_file_is_readable_only_by_its_owner() {
        let dir = alone("modes");
        save_in(&dir, "accounts.json", &json!({})).expect("a save");
        assert_eq!(
            fs::metadata(&dir).expect("the dir").permissions().mode() & 0o777,
            0o700
        );
        let file = fs::metadata(dir.join("accounts.json")).expect("the file");
        assert_eq!(file.permissions().mode() & 0o777, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A second save replaces the first and leaves no temporary file behind.
    #[test]
    fn a_second_save_replaces_the_first_and_leaves_nothing_behind() {
        let dir = alone("replace");
        save_in(&dir, "accounts.json", &json!({ "n": 1 })).expect("first");
        save_in(&dir, "accounts.json", &json!({ "n": 2 })).expect("second");
        assert_eq!(
            load_in(&dir, "accounts.json").expect("a load"),
            Some(json!({ "n": 2 }))
        );
        assert!(!dir.join("accounts.json.new").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn forgetting_a_file_that_is_not_there_succeeds() {
        assert!(forget("caldav-no-such-backend", "nothing.json").is_ok());
    }

    /// The directory is named for the backend and sits under the state directory, wherever that is on
    /// the machine running the test.
    #[test]
    fn the_directory_is_named_for_the_backend() {
        let dir = dir("imap").expect("a state directory");
        assert!(dir.ends_with("mcp-imap"), "{}", dir.display());
        assert!(dir.is_absolute(), "{}", dir.display());
    }
}
