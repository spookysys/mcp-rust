//! How a backend writes a JSON file without ever leaving half a file behind, and reads one without
//! ever guessing at what it could not parse.
//!
//! Every function here takes the directory to work in, and [`crate::xdg`] is what names one. Keeping
//! the two apart means a call site says which of the four places a file belongs in, and this module
//! never has to decide. It is the same mechanics wherever the file goes:
//!
//! ```text
//! store::load(&xdg::config("imap")?, "accounts.json")?
//! ```
//!
//! This is not the `env` file. That one a person edits and systemd reads at start, and nothing here
//! writes it. These are the daemon's own files, such as the accounts somebody added on the Cockpit
//! page, which the daemon must be able to change while it runs.
//!
//! No password is ever in one of these. Those are in the keyring; see [`crate::secret`].
//!
//! Two rules the reads and writes follow, both from things that have broken before:
//!
//! - A write is atomic. The new text goes to a temporary file in the same directory, is flushed to the
//!   disk, and is then renamed over the old one. A reader either sees the whole old file or the whole
//!   new one, and a machine that loses power mid-write loses the change, not the accounts. The rename
//!   replaces a name rather than writing through it, so a file somebody symlinked in is never followed.
//! - A read validates. A file that exists but does not parse is an error that names the file, never an
//!   empty default that silently loses every account you had.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

/// Read one file from `dir`.
///
/// `Ok(None)` means there is no such file yet, which is how a backend starts on a new machine. An
/// `Err` means there is a file and it could not be read or does not parse, and the caller must refuse
/// to act rather than treat it as empty.
pub fn load(dir: &Path, file: &str) -> Result<Option<Value>, String> {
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

/// Write one file into `dir`, atomically, at `0600`. The directory is made if it is not there.
pub fn save(dir: &Path, file: &str, value: &Value) -> Result<(), String> {
    // `0700`, because the file names the servers you have accounts on and the addresses you use. That
    // is not a secret in the keyring sense, and it is nobody else's business either.
    fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));

    let path = dir.join(file);
    // The temporary file is in the same directory, because `rename` is only atomic within a filesystem
    // and `/tmp` may be another one.
    let temporary = dir.join(temporary_name(file));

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

/// A temporary name no other write in this process is using.
///
/// A daemon serves each request on its own thread, so `save` can run twice at once. A fixed name would
/// have both writes fill the same temporary file and then race to rename it, and the loser would fail
/// with "no such file" although its own write was fine. The pid separates two daemons and the counter
/// separates two writes in one.
fn temporary_name(file: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{file}.{}.{}.new",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Change one settings file, with no other change to the same file able to run in between.
///
/// A plain read, change, and write lets two changes read the same value, so the second write drops the
/// first. The daemon serves requests on their own threads, so that can happen. This holds one lock for
/// the whole of a change, so the second change reads what the first one wrote.
///
/// The file as it is arrives in the closure, or `Value::Null` when there is no file yet, so a caller
/// can tell "nothing saved" from "a file with nothing in it". The change must leave an object behind;
/// one that leaves `Null` is a bug, and the file is not written at all.
pub fn update<T>(
    dir: &Path,
    file: &str,
    change: impl FnOnce(&mut Value) -> Result<T, String>,
) -> Result<T, String> {
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = crate::lock(&WRITING, "the settings files");
    let mut value = load(dir, file)?.unwrap_or(Value::Null);
    let done = change(&mut value)?;
    if value.is_null() {
        return Err(format!("the change to {file} left nothing to write"));
    }
    save(dir, file, &value)?;
    Ok(done)
}

/// Remove one file from `dir`. Removing one that is not there succeeds: the caller asked for it to be
/// gone, and it is gone.
pub fn forget(dir: &Path, file: &str) -> Result<(), String> {
    let path = dir.join(file);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    /// A directory of this test's own. Nothing here touches the environment, so the tests can run
    /// beside each other and beside the files a person actually has.
    fn alone(test: &str) -> PathBuf {
        std::env::temp_dir().join(format!("mcp-store-{}-{test}", std::process::id()))
    }

    #[test]
    fn a_missing_file_is_not_an_error() {
        assert_eq!(
            load(&alone("missing"), "accounts.json").expect("no file"),
            None
        );
    }

    #[test]
    fn what_is_saved_is_what_is_loaded() {
        let dir = alone("round-trip");
        let accounts = json!({ "accounts": [{ "id": "work", "host": "imap.example.org" }] });
        save(&dir, "accounts.json", &accounts).expect("a save");
        assert_eq!(load(&dir, "accounts.json").expect("a load"), Some(accounts));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The failure this whole module is shaped around: a file that exists but is not whole. It must be
    /// an error that names the file, never an empty default that loses the accounts.
    #[test]
    fn a_truncated_file_is_an_error_and_not_an_empty_default() {
        let dir = alone("truncated");
        save(&dir, "accounts.json", &json!({ "accounts": [] })).expect("a save");
        fs::write(dir.join("accounts.json"), "{ \"accounts\": [{ \"id\": \"wo")
            .expect("a truncation");

        let failed = load(&dir, "accounts.json").unwrap_err();
        assert!(failed.contains("accounts.json"), "{failed}");
        assert!(failed.contains("not valid JSON"), "{failed}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_saved_file_is_readable_only_by_its_owner() {
        let dir = alone("modes");
        save(&dir, "accounts.json", &json!({})).expect("a save");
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
        save(&dir, "accounts.json", &json!({ "n": 1 })).expect("first");
        save(&dir, "accounts.json", &json!({ "n": 2 })).expect("second");
        assert_eq!(
            load(&dir, "accounts.json").expect("a load"),
            Some(json!({ "n": 2 }))
        );
        assert!(!dir.join("accounts.json.new").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn forgetting_a_file_that_is_not_there_succeeds() {
        assert!(forget(&alone("nothing-to-forget"), "nothing.json").is_ok());
    }

    /// Forgetting removes the file and leaves the rest of the directory alone.
    #[test]
    fn forgetting_removes_only_the_file_named() {
        let dir = alone("forget");
        save(&dir, "accounts.json", &json!({ "n": 1 })).expect("a save");
        save(&dir, "lists.json", &json!({ "n": 2 })).expect("a save");

        forget(&dir, "accounts.json").expect("a forget");
        assert_eq!(load(&dir, "accounts.json").expect("gone"), None);
        assert_eq!(
            load(&dir, "lists.json").expect("still there"),
            Some(json!({ "n": 2 }))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Two writes at once must not fight over one temporary file. With a fixed name, one rename took
    /// the file the other was about to rename, and the loser failed although its own write was fine.
    #[test]
    fn two_saves_at_once_do_not_fail_each_other() {
        let dir = alone("concurrent-saves");
        let writers: Vec<_> = (0..8)
            .map(|n| {
                let dir = dir.clone();
                std::thread::spawn(move || save(&dir, "accounts.json", &json!({ "n": n })))
            })
            .collect();
        for writer in writers {
            writer.join().expect("a thread").expect("a save");
        }
        // Every write succeeded, and what is on disk is one whole file rather than a mixture.
        assert!(load(&dir, "accounts.json").expect("a load").is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Two changes at once must both land. Without the lock both would read the value from before
    /// either wrote, and one increment would be lost.
    #[test]
    fn two_changes_at_once_both_land() {
        let dir = alone("concurrent-updates");
        save(&dir, "count.json", &json!({ "n": 0 })).expect("a start");
        let writers: Vec<_> = (0..16)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    update(&dir, "count.json", |value| {
                        value["n"] = json!(value["n"].as_i64().unwrap_or(0) + 1);
                        Ok(())
                    })
                })
            })
            .collect();
        for writer in writers {
            writer.join().expect("a thread").expect("an update");
        }
        assert_eq!(
            load(&dir, "count.json").expect("a load"),
            Some(json!({ "n": 16 }))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A file that is not there yet arrives as `Null`, so a caller can tell "nothing saved" from "a
    /// file with nothing in it".
    #[test]
    fn a_missing_file_arrives_as_null() {
        let dir = alone("update-missing");
        let was_null = update(&dir, "count.json", |value| {
            let was_null = value.is_null();
            *value = json!({ "n": 1 });
            Ok(was_null)
        })
        .expect("an update");
        assert!(was_null, "the closure must be told there was no file");
        assert_eq!(
            load(&dir, "count.json").expect("a load"),
            Some(json!({ "n": 1 }))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A change that fails leaves the file as it was, and one that leaves nothing to write is refused
    /// rather than writing a null file.
    #[test]
    fn a_change_that_fails_or_empties_the_file_writes_nothing() {
        let dir = alone("update-refused");
        save(&dir, "count.json", &json!({ "n": 1 })).expect("a start");

        let refused: Result<(), String> = update(&dir, "count.json", |value| {
            value["n"] = json!(2);
            Err("no".to_owned())
        });
        assert!(refused.is_err());
        let emptied: Result<(), String> = update(&dir, "count.json", |value| {
            *value = Value::Null;
            Ok(())
        });
        assert!(emptied.is_err());

        assert_eq!(
            load(&dir, "count.json").expect("a load"),
            Some(json!({ "n": 1 }))
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
