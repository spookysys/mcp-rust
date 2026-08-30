//! What both test binaries need to start a daemon of their own.
//!
//! It is here rather than in each because the two would otherwise keep separate copies of one rule:
//! that a test daemon must be pointed at its own directories before it starts.
//!
//! Each test binary compiles its own copy of this and uses the part it needs, so what one of them does
//! not call is not dead code, only unused there.
#![allow(dead_code)]

use std::sync::{Mutex, MutexGuard, Once};

use mcp::testing::{Conn, Daemon};

/// A daemon, and the lock that makes this test the only one running.
///
/// Every daemon here reads the same settings file, because it lives under `$XDG_CONFIG_HOME` and that
/// is one directory per process, not one per test. The same lock is what makes setting the variable
/// safe: a child inherits this process's environment, so it has to be set here rather than passed in,
/// and no spawn may run while it is being written.
pub struct Alone {
    daemon: Daemon,
    _held: MutexGuard<'static, ()>,
}

impl std::ops::Deref for Alone {
    type Target = Daemon;

    fn deref(&self) -> &Daemon {
        &self.daemon
    }
}

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

pub fn daemon() -> Alone {
    static PREPARED: Once = Once::new();

    let held = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    PREPARED.call_once(|| {
        let mine = std::env::temp_dir().join(format!("mcp-browser-tests-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&mine);
        // SAFETY: the lock above means no other thread of this binary is running a test, so none is
        // spawning a process or reading the environment. `Once` means this runs exactly once.
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", mine.join("config"));
            std::env::set_var("XDG_DATA_HOME", mine.join("data"));
            std::env::set_var("XDG_CACHE_HOME", mine.join("cache"));
        }
    });
    Alone {
        daemon: Daemon::start(env!("CARGO_BIN_EXE_browserd"), "browser"),
        _held: held,
    }
}

/// The names of the tools a door offers.
pub fn tool_names(conn: &mut Conn) -> Vec<String> {
    conn.list_all("tools/list", "tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("a name").to_owned())
        .collect()
}
