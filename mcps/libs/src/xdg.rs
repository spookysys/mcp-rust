//! The four directories a backend keeps files in, and which one a file belongs in.
//!
//! The XDG base directory specification gives a program five places and a reason for each. Using one
//! for everything loses the distinction that makes them worth having, in either direction: a cache in
//! the data directory is backed up for ever, and an account in the state directory is thrown away by
//! anyone who reads the specification and tidies up.
//!
//! | this | holds | losing it costs |
//! |---|---|---|
//! | [`config`] | settings that decide how the daemon behaves: which server, which account | the setup |
//! | [`data`] | what the daemon owns and the person would miss: a message store, a database | the data |
//! | [`state`] | what survives a restart but nobody would mourn: a sync cursor, a last-seen id | a resync |
//! | [`cache`] | anything that can be fetched or computed again | a moment |
//!
//! Each honours its variable and falls back to the specification's default, because the variables are
//! usually unset: a person who has moved theirs is obeyed, and everybody else gets `~/.config` and its
//! siblings. That fallback is also what lets a test point a daemon at a directory of its own.
//!
//! [`runtime`] is the fifth, and the odd one: it is where the sockets and locks live, it is wiped at
//! logout, and it hands back the directory itself rather than one named for a backend, because a
//! socket is a file sitting directly in it. Every XDG variable this crate reads, it reads here.
//! `mcpcat` and `xtask` read their own, because both depend on nothing and that is worth more than
//! sharing six lines.
//!
//! A password is in none of them. It lives in the login keyring; see [`crate::secret`].

use std::ffi::OsString;
use std::path::PathBuf;

/// Settings that decide how the daemon behaves. `~/.config/mcp-<name>/`.
///
/// This is the directory the `env` file is already in, the one a person edits and systemd reads at
/// start. What a backend writes here is its own: the accounts and servers somebody set on the Cockpit
/// page. The two owners never touch each other's files.
pub fn config(name: &str) -> Result<PathBuf, String> {
    under("XDG_CONFIG_HOME", ".config", name)
}

/// What the daemon owns and the person would miss. `~/.local/share/mcp-<name>/`.
///
/// A SQLite database goes here, as `data("signal")?.join("messages.sqlite")`. Nothing in this
/// repository has one yet.
pub fn data(name: &str) -> Result<PathBuf, String> {
    under("XDG_DATA_HOME", ".local/share", name)
}

/// What survives a restart and would cost a resync, not an account. `~/.local/state/mcp-<name>/`.
///
/// A sync cursor or a last-seen message id belongs here. If losing the file would make somebody type
/// their account details again, it is [`config`], not this.
pub fn state(name: &str) -> Result<PathBuf, String> {
    under("XDG_STATE_HOME", ".local/state", name)
}

/// Anything that can be fetched or computed again. `~/.cache/mcp-<name>/`.
///
/// Write here only what the daemon can rebuild without asking anybody. Somebody may delete this
/// directory at any moment, and nothing may break when they do.
pub fn cache(name: &str) -> Result<PathBuf, String> {
    under("XDG_CACHE_HOME", ".cache", name)
}

/// Where the sockets and the locks go, wiped when the session ends. `$XDG_RUNTIME_DIR`.
///
/// The directory itself, not one named for a backend: a socket is `mcp-<name>-<door>.sock` sitting
/// directly in it. This one has no fallback, because it has no sensible default. systemd sets it for
/// every user session, and it is `0700`, which is what makes a socket in it private without a token.
/// A daemon that cannot find it cannot listen at all, so the message says which variable is missing.
pub fn runtime() -> Result<PathBuf, String> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            "XDG_RUNTIME_DIR is not set, so there is no per-user runtime directory to listen in"
                .to_owned()
        })
}

/// One backend's directory under one of the base directories.
///
/// The variable wins when it is set to something. An empty value counts as unset, which is what the
/// specification says and what a shell that exports an unset variable produces.
fn under(variable: &str, fallback: &str, name: &str) -> Result<PathBuf, String> {
    let base = base(
        std::env::var_os(variable),
        std::env::var_os("HOME"),
        variable,
        fallback,
    )?;
    Ok(base.join(format!("mcp-{name}")))
}

/// The base directory, from the two variables that decide it.
///
/// Separate from [`under`] so the fallback can be tested. Reading the environment in a test is not
/// safe: a variable is one per process and the tests share it.
fn base(
    set: Option<OsString>,
    home: Option<OsString>,
    variable: &str,
    fallback: &str,
) -> Result<PathBuf, String> {
    match set {
        Some(base) if !base.is_empty() => Ok(PathBuf::from(base)),
        _ => Ok(home
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                format!("neither {variable} nor HOME is set, so there is nowhere to keep files")
            })?
            .join(fallback)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_variable_that_is_set_decides_where_files_go() {
        let chosen = base(
            Some("/somewhere/else".into()),
            Some("/home/nobody".into()),
            "XDG_CONFIG_HOME",
            ".config",
        )
        .expect("the variable");
        assert_eq!(chosen, PathBuf::from("/somewhere/else"));
    }

    /// The usual case: these variables are unset on most machines, so the default is what nearly every
    /// backend actually uses.
    #[test]
    fn an_unset_or_empty_variable_falls_back_to_the_default_under_home() {
        for unset in [None, Some(OsString::new())] {
            let chosen = base(
                unset,
                Some("/home/nobody".into()),
                "XDG_CONFIG_HOME",
                ".config",
            )
            .expect("the fallback");
            assert_eq!(chosen, PathBuf::from("/home/nobody/.config"));
        }
    }

    /// With neither there is nowhere to write, and the message names both so the person knows what to
    /// set.
    #[test]
    fn with_no_variable_and_no_home_the_error_names_both() {
        let failed = base(None, None, "XDG_DATA_HOME", ".local/share").unwrap_err();
        assert!(failed.contains("XDG_DATA_HOME"), "{failed}");
        assert!(failed.contains("HOME"), "{failed}");
    }

    /// Every backend gets its own directory, named for it, under whichever base applies.
    #[test]
    fn each_backend_gets_a_directory_named_for_it() {
        for place in [config("imap"), data("imap"), state("imap"), cache("imap")] {
            let dir = place.expect("a directory");
            assert!(dir.ends_with("mcp-imap"), "{}", dir.display());
            assert!(dir.is_absolute(), "{}", dir.display());
        }
    }

    /// The four are different places. Putting a cache where the accounts are would be invisible until
    /// somebody cleaned it out.
    #[test]
    fn the_four_places_are_not_the_same_place() {
        let places = [
            config("imap").expect("config"),
            data("imap").expect("data"),
            state("imap").expect("state"),
            cache("imap").expect("cache"),
        ];
        for (at, one) in places.iter().enumerate() {
            for other in &places[at + 1..] {
                assert_ne!(one, other, "two places resolved the same");
            }
        }
    }
}
