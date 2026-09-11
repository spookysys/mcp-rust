//! The daemon's own record of what happened, one line per event, filed by systemd.
//!
//! Much of a daemon works where no reply can carry the story: a poll behind an answer, a wait on a
//! claim, a retry between attempts. When one of those goes wrong, this record is what a person
//! searches. Each record is one line on stderr, and because the service runs under systemd, the
//! journal stores it: `journalctl --user -u mcp-<name>` reads it back, `-p` filters by priority,
//! `-g` searches. The line starts with the `<N>` priority prefix from sd-daemon(3), so journald
//! knows the level with no library between us and it, and no log file of our own to rotate.
//!
//! [`error!`](crate::journal::error) and [`warn!`](crate::journal::warn) are always written.
//! [`info!`](crate::journal::info) too, because [`Level::Info`] is the lowest a person can choose;
//! [`debug!`](crate::journal::debug) and [`trace!`](crate::journal::trace) are gated by [`set`],
//! and a gated record costs one atomic load and formats nothing.
//!
//! Write a short verb first and then `key=value` pairs, one event per line, so `journalctl -g`
//! finds an item's whole story by its id. Never write a secret, a caption, a prompt, or a request
//! body: the journal says what happened, not what the data was.

use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};

/// How much the daemon writes: the three levels a person can choose. Errors and warnings are not
/// on this scale; they are always written.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Info = 0,
    Debug = 1,
    Trace = 2,
}

impl Level {
    /// The level a setting names, or `None` for a word that is not one of the three.
    pub fn parse(name: &str) -> Option<Level> {
        match name {
            "info" => Some(Level::Info),
            "debug" => Some(Level::Debug),
            "trace" => Some(Level::Trace),
            _ => None,
        }
    }

    /// The name, as a status card reports it and [`Level::parse`] reads it.
    pub fn name(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Debug => "debug",
            Level::Trace => "trace",
        }
    }
}

static GATE: AtomicU8 = AtomicU8::new(Level::Info as u8);

/// Choose how much is written from now on. A thread already formatting a line finishes it.
pub fn set(level: Level) {
    GATE.store(level as u8, Ordering::Relaxed);
}

/// The level in force, for a status card.
pub fn level() -> Level {
    match GATE.load(Ordering::Relaxed) {
        2 => Level::Trace,
        1 => Level::Debug,
        _ => Level::Info,
    }
}

/// True when records of `level` are being written. The macros ask this; call it directly only to
/// skip building something expensive for a line that would be dropped.
pub fn says(level: Level) -> bool {
    GATE.load(Ordering::Relaxed) >= level as u8
}

/// Write one record under `priority`, syslog's numbering (3 err, 4 warning, 6 info, 7 debug). The
/// macros call this. One write under the stderr lock, so lines from two threads never interleave.
pub fn write(priority: u8, args: std::fmt::Arguments<'_>) {
    let line = format!("<{priority}>{args}\n");
    let _ = std::io::stderr().lock().write_all(line.as_bytes());
}

/// A fault: something that should have happened did not. Always written.
#[macro_export]
#[doc(hidden)]
macro_rules! __journal_error {
    ($($arg:tt)*) => { $crate::journal::write(3, format_args!($($arg)*)) };
}

/// Something a person should look at, from a path whose reply nobody reads. Always written.
#[macro_export]
#[doc(hidden)]
macro_rules! __journal_warn {
    ($($arg:tt)*) => { $crate::journal::write(4, format_args!($($arg)*)) };
}

/// The narrative: a call's start and end, a state change, a submission. Written at every level.
#[macro_export]
#[doc(hidden)]
macro_rules! __journal_info {
    ($($arg:tt)*) => { $crate::journal::write(6, format_args!($($arg)*)) };
}

/// The mechanism: claims, reservations, the decisions between steps. Written at `debug` and up.
#[macro_export]
#[doc(hidden)]
macro_rules! __journal_debug {
    ($($arg:tt)*) => {
        if $crate::journal::says($crate::journal::Level::Debug) {
            $crate::journal::write(7, format_args!($($arg)*));
        }
    };
}

/// The detail behind one step: a request URL with its duration, a command line. `trace` only.
#[macro_export]
#[doc(hidden)]
macro_rules! __journal_trace {
    ($($arg:tt)*) => {
        if $crate::journal::says($crate::journal::Level::Trace) {
            $crate::journal::write(7, format_args!($($arg)*));
        }
    };
}

pub use crate::__journal_debug as debug;
pub use crate::__journal_error as error;
pub use crate::__journal_info as info;
pub use crate::__journal_trace as trace;
pub use crate::__journal_warn as warn;

#[cfg(test)]
mod tests {
    use super::*;

    /// The gate is what the tests can reach without a child process; test 14 of mediacaption
    /// checks the lines themselves through a daemon's captured stderr.
    #[test]
    fn the_gate_opens_downward_and_reports_itself() {
        assert_eq!(level(), Level::Info);
        assert!(says(Level::Info));
        assert!(!says(Level::Debug));
        set(Level::Trace);
        assert!(says(Level::Debug) && says(Level::Trace));
        assert_eq!(level().name(), "trace");
        set(Level::Info);
        assert!(!says(Level::Debug));
        assert_eq!(Level::parse("debug"), Some(Level::Debug));
        assert_eq!(Level::parse("loud"), None);
    }
}
