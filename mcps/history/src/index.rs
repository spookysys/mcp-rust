//! The search index: what was said, where, and when, in one SQLite file.
//!
//! The index keeps every conversation that it has read, for ever. The clients' stores do not: a client
//! deletes or compresses old files, the archive moves them, and a person deletes some. So the index can
//! hold the only local copy of a conversation's text, and it lives in the data directory. A
//! conversation that left its store keeps its turns here, with `gone` set. Each hit identifies its
//! source conversation and turn. A refresh adds what is new; a search alone only opens the index.
//!
//! ```text
//! session   one row per conversation: its client, its id, its name, where it ran, when, and the
//!           stamp of the source it was read from. The stamp is what says whether to read it again.
//! turn      one row per thing said, in an FTS5 table: the text, and beside it which conversation,
//!           which turn, who said it and when. FTS5 is why this is a database: it is the term index,
//!           the ranking, and the snippet, and writing those three by hand is a worse idea than
//!           taking SQLite's word for them.
//! ```
//!
//! # Reading it while it is being written
//!
//! Searches use independent read-only connections. WAL lets them read committed data during refresh writes.
//! Each conversation update remains atomic. One answer reads one [`Snapshot`]: the cursors, the turns
//! read from the sources after them, and every query come from the same committed state, also when a
//! refresh commits in the middle of the answer.
//!
//! # Reading current conversations
//!
//! Each session row records the cursor where its last read stopped. Searches read both the index and
//! any newer turns from changed sources in memory, and refreshes append from that cursor unless a file
//! was rewritten in place. `crate::work::read_chat` reads current source files directly.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{RwLock, RwLockReadGuard};

use mcp::{Value, json};
use rusqlite::{Connection, OpenFlags, params};

use crate::settings;
use crate::source::{Client, Found};

// Whether the file is open and its schema current. The first use sets it up under the write lock, so
// the move from the old place and the schema change happen once, before any connection.
static READY: RwLock<bool> = RwLock::new(false);

struct Index {
    conn: Connection,
}

fn poisoned() -> ! {
    eprintln!("the search index lifecycle lock is poisoned");
    std::process::abort()
}

fn ready() -> Result<RwLockReadGuard<'static, bool>, String> {
    loop {
        let guard = READY.read().unwrap_or_else(|_| poisoned());
        if *guard {
            return Ok(guard);
        }
        drop(guard);
        let mut guard = READY.write().unwrap_or_else(|_| poisoned());
        if !*guard {
            connect(&path()?)?;
            *guard = true;
        }
    }
}

/// The index file's name, in the data directory.
const FILE: &str = "index.sqlite";

/// The schema. Written with `if not exists` so that opening an empty file makes a usable index.
///
/// `cursor` is where the read of this conversation stopped, in the source's own terms. A search hands
/// it back to the reader to ask for only what is new since, which is how an answer includes turns the
/// index has not caught up with.
///
/// `archived` names the conversation's files in the archive, one per line, or is empty for a
/// conversation that was never archived. `restored` is when `restore_chat` last brought it back, in
/// seconds since the epoch, or 0. See `crate::archive`.
///
/// `gone` is when a refresh first found the conversation missing from its store, or 0 while the store
/// has it. The turns stay, so a search still finds it, and the answer says that its files are gone.
const SCHEMA: &str = "
create table if not exists session (
    client   text not null,
    id       text not null,
    title    text not null,
    dir      text not null,
    sub      integer not null,
    started  integer not null,
    updated  integer not null,
    turns    integer not null,
    stamp    text not null,
    key      text not null,
    cursor   text not null default '',
    archived text not null default '',
    restored integer not null default 0,
    gone     integer not null default 0,
    primary key (client, id)
);

create virtual table if not exists turn using fts5(
    text,
    client  unindexed,
    session unindexed,
    ordinal unindexed,
    role    unindexed,
    at      unindexed,
    sub     unindexed,
    tokenize = 'unicode61 remove_diacritics 2'
);
";

/// The columns that `session` gained after files of it existed, with their definitions. Opening an
/// older file adds the ones it does not have, and their defaults fill the rows that are there. The
/// index can hold the only copy of a conversation, so a new shape never drops an old file.
const ADDED: &[(&str, &str)] = &[
    ("cursor", "text not null default ''"),
    ("archived", "text not null default ''"),
    ("restored", "integer not null default 0"),
    ("gone", "integer not null default 0"),
];

/// The schema's version, in the index file's own `user_version`. A file with a higher number was
/// written by a newer History, which can have changed what a column means, so it is refused rather
/// than read or changed.
const VERSION: i64 = 4;

/// Where the index lives.
pub fn path() -> Result<PathBuf, String> {
    Ok(mcp::xdg::data("history")?.join(FILE))
}

/// Where the index lived before it kept history for ever: the cache directory.
fn old_path() -> Result<PathBuf, String> {
    Ok(mcp::xdg::cache("history")?.join(FILE))
}

/// What the index takes on disk, or `None` when there is no file yet.
///
/// The whole file, free pages included: SQLite hands space back to a later write rather than to the
/// filesystem, so a read that replaces a conversation reuses what the old one took. That is the
/// number a person sees in a file manager, which is the one to show them.
pub fn on_disk() -> Result<Option<u64>, String> {
    let at = path()?;
    match std::fs::metadata(&at) {
        Ok(meta) => Ok(Some(meta.len())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot measure {}: {e}", at.display())),
    }
}

/// A size as a person reads one: `284 MB`, `1.4 GB`.
///
/// Powers of 1024 and the labels people use for them, which is what every file manager on this
/// machine shows. One decimal above a gigabyte and none below it, because the second digit of a
/// gigabyte is finer than anything a person does about it.
pub fn readable(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    match bytes {
        n if n >= GB => format!("{:.1} GB", n as f64 / GB as f64),
        n if n >= MB => format!("{} MB", n / MB),
        n if n >= KB => format!("{} kB", n / KB),
        n => format!("{n} bytes"),
    }
}

/// Open a connection once the index is set up, and let SQLite coordinate independent connections.
fn access<T>(
    readonly: bool,
    work: impl FnOnce(&mut Index) -> Result<T, String>,
) -> Result<T, String> {
    let _guard = ready()?;
    let flags = if readonly {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let conn = Connection::open_with_flags(path()?, flags).map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(10))
        .map_err(|e| e.to_string())?;
    work(&mut Index { conn })
}

fn with<T>(work: impl FnOnce(&mut Index) -> Result<T, String>) -> Result<T, String> {
    access(false, work)
}

fn read<T>(work: impl FnOnce(&mut Index) -> Result<T, String>) -> Result<T, String> {
    access(true, work)
}

/// Open the file and make sure the schema is there.
fn connect(at: &Path) -> Result<Connection, String> {
    if let Some(dir) = at.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot protect {}: {e}", dir.display()))?;
    }
    move_from(&old_path()?, at)?;
    // The index contains conversation text.
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(at)
        .and_then(|file| file.set_permissions(std::fs::Permissions::from_mode(0o600)))
        .map_err(|e| format!("cannot protect {}: {e}", at.display()))?;
    let conn = Connection::open(at).map_err(|e| format!("cannot open {}: {e}", at.display()))?;
    // A page and a search can want the index at once, and the writer is one transaction at a time.
    let _ = conn.busy_timeout(std::time::Duration::from_secs(10));
    conn.execute_batch("pragma journal_mode=WAL;")
        .map_err(|e| e.to_string())?;
    let version: i64 = conn
        .query_row("pragma user_version", [], |row| row.get(0))
        .map_err(|e| format!("cannot read {}: {e}", at.display()))?;
    if version > VERSION {
        return Err(format!(
            "{} was written by a newer version of History, so this one leaves it alone; install \
             the newer one again",
            at.display()
        ));
    }
    conn.execute_batch(SCHEMA)
        .map_err(|e| format!("cannot set up {}: {e}", at.display()))?;
    let mut have = HashSet::new();
    {
        let mut query = conn
            .prepare("select name from pragma_table_info('session')")
            .map_err(|e| e.to_string())?;
        let names = query
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for name in names {
            have.insert(name.map_err(|e| e.to_string())?);
        }
    }
    for (column, definition) in ADDED {
        if !have.contains(*column) {
            conn.execute_batch(&format!(
                "alter table session add column {column} {definition}"
            ))
            .map_err(|e| format!("cannot add {column} to {}: {e}", at.display()))?;
        }
    }
    conn.execute_batch(&format!("pragma user_version = {VERSION}"))
        .map_err(|e| format!("cannot mark {}: {e}", at.display()))?;
    Ok(conn)
}

/// Move an index from its old place to `to`, once: only when `to` does not exist yet.
///
/// The old file's write-ahead log is folded into it first, so the one file that moves holds every
/// committed write. A rename is enough on one filesystem; across two, the file is copied and the old
/// one removed after the copy.
fn move_from(old: &Path, to: &Path) -> Result<(), String> {
    if to.exists() || !old.exists() {
        return Ok(());
    }
    let conn = Connection::open(old).map_err(|e| format!("cannot open {}: {e}", old.display()))?;
    conn.query_row("pragma wal_checkpoint(truncate)", [], |_| Ok(()))
        .map_err(|e| format!("cannot finish the writes in {}: {e}", old.display()))?;
    drop(conn);
    if std::fs::rename(old, to).is_err() {
        std::fs::copy(old, to)
            .map_err(|e| format!("cannot copy {} to {}: {e}", old.display(), to.display()))?;
        std::fs::remove_file(old).map_err(|e| format!("cannot remove {}: {e}", old.display()))?;
    }
    for extra in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{extra}", old.display()));
    }
    Ok(())
}

/// What one refresh did, for a caller that has to say something afterwards.
#[derive(Debug, Default, Clone)]
pub struct Tally {
    /// Conversations read again, and conversations that were already current.
    pub read: usize,
    pub current: usize,
    /// Conversations that this refresh found missing from their stores for the first time.
    pub gone: usize,
    /// Turns in the index now.
    pub turns: usize,
    /// One line per client that could not be read, and why.
    pub trouble: Vec<String>,
}

/// Read every client's conversations again, as far as they have changed.
///
/// `report` is told what is happening while it happens, because a first run over years of history
/// takes a minute and a caller that can say so should. `cancelled` is asked between conversations, so
/// a caller that has gone does not keep the daemon reading gigabytes.
pub fn refresh(
    report: &mut dyn FnMut(&str),
    cancelled: &dyn Fn() -> bool,
) -> Result<Tally, String> {
    let mut tally = Tally::default();
    let mut known = known()?;
    // Conversations marked gone that their store has again, such as a restored one.
    let mut back: Vec<(String, String)> = Vec::new();

    for (client, setting) in settings::all()? {
        if cancelled() {
            report("stopped at your request");
            return Ok(tally);
        }
        if setting.path.trim().is_empty() {
            // A client that is not read says nothing about its conversations.
            known.retain(|(name, _), _| name != client.name());
            continue;
        }
        let at = PathBuf::from(&setting.path);
        let found = match client.sessions(&at) {
            Ok(found) => found,
            Err(why) => {
                tally.trouble.push(format!("{}: {why}", client.label()));
                // An unreadable store is not evidence that its conversations were deleted.
                known.retain(|(name, _), _| name != client.name());
                continue;
            }
        };
        report(&format!(
            "{}: {} conversations",
            client.label(),
            found.len()
        ));

        for mut session in found {
            if cancelled() {
                report("stopped at your request");
                return Ok(tally);
            }
            let key = (client.name().to_owned(), session.id.clone());
            session.stamp = folded_stamp(&at, &session);
            let before = known.remove(&key);
            if before.as_ref().is_some_and(|before| before.gone != 0) {
                back.push(key.clone());
            }
            let before = match before {
                Some(before) if before.stamp == session.stamp => {
                    tally.current += 1;
                    continue;
                }
                other => other,
            };

            let turns = match before {
                Some(ref before) if before.turns > 0 && !before.cursor.is_empty() => {
                    match client.messages_from(&at, &session, Some(&before.cursor)) {
                        Ok(read) if !read.restart => {
                            let total = before.turns + read.messages.len();
                            append(client, &session, before, &read)?;
                            total
                        }
                        Ok(_) => {
                            let read = match client.messages(&at, &session) {
                                Ok(read) => read,
                                Err(why) => {
                                    tally.trouble.push(format!("{}: {why}", client.label()));
                                    continue;
                                }
                            };
                            let total = read.messages.len();
                            write(client, &session, &read, Some(before))?;
                            total
                        }
                        Err(why) => {
                            tally.trouble.push(format!("{}: {why}", client.label()));
                            continue;
                        }
                    }
                }
                _ => {
                    let read = match client.messages(&at, &session) {
                        Ok(read) => read,
                        Err(why) => {
                            // One conversation that cannot be read is not the end of the refresh. The others
                            // are still worth having, and the one that failed says why on the report.
                            tally.trouble.push(format!("{}: {why}", client.label()));
                            continue;
                        }
                    };
                    let total = read.messages.len();
                    write(client, &session, &read, before.as_ref())?;
                    total
                }
            };
            tally.read += 1;
            report(&format!(
                "{}: {} - {} turns",
                client.label(),
                if session.title.is_empty() {
                    session.id.as_str()
                } else {
                    session.title.as_str()
                },
                turns
            ));
        }
    }

    // A conversation that the store no longer has keeps its turns. A person deleted it, the client
    // removed it, the archive moved it, or a reader no longer sees its file; the index cannot tell
    // which, and only the first is a wish to forget it.
    let left: Vec<(String, String)> = known
        .into_iter()
        .filter(|(_, before)| before.gone == 0)
        .map(|(key, _)| key)
        .collect();
    tally.gone = left.len();
    set_gone(&left, now())?;
    set_gone(&back, 0)?;
    tally.turns = total_turns()?;
    Ok(tally)
}

/// What the index already has of one conversation.
#[derive(Debug, Clone)]
pub struct Known {
    /// The stamp of the source it was read from.
    pub stamp: String,
    /// Where that read stopped, in the source's own terms: handed back to the reader to ask for only
    /// what is new since.
    pub cursor: String,
    /// How many turns the index holds for it, which is where a later read's turn numbers begin.
    pub turns: usize,
    /// What the conversation is called in the index, kept when the source has no title of its own.
    pub title: String,
    /// When the index's newest turn for it was said.
    pub updated: i64,
    /// Whether every turn the index holds for it is a subagent's.
    pub sub: bool,
    /// When `restore_chat` last brought it back, or 0.
    pub restored: i64,
    /// When a refresh first found it missing from its store, or 0.
    pub gone: i64,
}

/// Every conversation the index already has, with what says whether it needs another read.
pub fn known() -> Result<HashMap<(String, String), Known>, String> {
    read(|index| known_on(&index.conn))
}

/// One consistent view of the index for the length of one answer.
///
/// A read transaction in WAL mode sees the index as it was at its first read, whatever a refresh
/// commits afterwards, and it does not block that refresh. So the cursors that say where the
/// sources' new turns begin, and the rows that the queries find, describe the same moment, and the
/// turn numbers of the two halves of an answer agree.
pub struct Snapshot {
    conn: Connection,
    // Dropped after the connection, because fields drop in order.
    _ready: RwLockReadGuard<'static, bool>,
}

impl Snapshot {
    pub fn open() -> Result<Snapshot, String> {
        let ready = ready()?;
        Ok(Snapshot {
            conn: snapshot_on(&path()?)?,
            _ready: ready,
        })
    }

    /// Every conversation the index has in this view.
    pub fn known(&self) -> Result<HashMap<(String, String), Known>, String> {
        known_on(&self.conn)
    }
}

/// Open `at` read-only and start the read transaction that fixes what it sees.
fn snapshot_on(at: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(at, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(10))
        .map_err(|e| e.to_string())?;
    conn.execute_batch("begin").map_err(|e| e.to_string())?;
    // The view is fixed at the first read, not at `begin`.
    conn.query_row("select count(*) from session", [], |_| Ok(()))
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

fn known_on(conn: &Connection) -> Result<HashMap<(String, String), Known>, String> {
    {
        let mut query = conn
            .prepare(
                "select client, id, stamp, cursor, turns, title, updated, sub, restored, gone \
             from session",
            )
            .map_err(|e| e.to_string())?;
        let rows = query
            .query_map([], |row| {
                Ok((
                    (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
                    Known {
                        stamp: row.get(2)?,
                        cursor: row.get(3)?,
                        turns: row.get::<_, i64>(4)?.max(0) as usize,
                        title: row.get(5)?,
                        updated: row.get(6)?,
                        sub: row.get::<_, i64>(7)? != 0,
                        restored: row.get(8)?,
                        gone: row.get(9)?,
                    },
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut out = HashMap::new();
        for row in rows {
            let (key, known) = row.map_err(|e| e.to_string())?;
            out.insert(key, known);
        }
        Ok(out)
    }
}

/// The stamp as the index keeps it.
///
/// The store the conversation came from and the files that hold it are part of it, because the same
/// conversation id under another store is another conversation. A reader hands up the source's own
/// marker; this is what makes it answer "has this conversation changed" for this machine.
pub(crate) fn folded_stamp(at: &Path, session: &Found) -> String {
    format!("{}:{}:{}", at.display(), session.key, session.stamp)
}

/// Append what a conversation said since its cursor, leaving its earlier turns in place.
///
/// One transaction: the new turns arrive at the end of the conversation, and the session row moves
/// its count, stamp, and cursor forward with them.
fn append(
    client: Client,
    found: &Found,
    before: &Known,
    read: &crate::source::Reading,
) -> Result<(), String> {
    let messages = &read.messages;
    let updated = messages
        .iter()
        .map(|m| m.at)
        .filter(|t| *t > 0)
        .max()
        .unwrap_or(found.updated)
        .max(before.updated);
    let title = if found.title.is_empty() {
        before.title.clone()
    } else {
        found.title.clone()
    };
    let sub = found.sub || (before.sub && messages.iter().all(|m| m.sub));
    let turns = (before.turns + messages.len()) as i64;
    let base = before.turns;
    let client_name = client.name().to_owned();
    let cursor = read.cursor.clone();

    with(move |index| {
        let tx = index.conn.transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "update session
             set title = ?3, dir = ?4, sub = ?5, updated = ?6, turns = ?7,
                 stamp = ?8, key = ?9, cursor = ?10
             where client = ?1 and id = ?2",
            params![
                client_name,
                found.id,
                title,
                found.dir,
                sub as i64,
                updated,
                turns,
                found.stamp,
                found.key,
                cursor
            ],
        )
        .map_err(|e| e.to_string())?;

        let mut insert = tx
            .prepare(
                "insert into turn (text, client, session, ordinal, role, at, sub)
                 values (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .map_err(|e| e.to_string())?;
        for (position, message) in messages.iter().enumerate() {
            insert
                .execute(params![
                    message.text,
                    client_name,
                    found.id,
                    (base + position) as i64,
                    message.role.name(),
                    message.at,
                    message.sub as i64
                ])
                .map_err(|e| e.to_string())?;
        }
        drop(insert);
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    })
}

/// Replace one conversation in the index with what was just read out of the source.
///
/// One transaction: the old turns go, the new ones arrive, and the row saying when this conversation
/// was last read arrives with them. A search running at that moment sees the conversation before or
/// after, never half of it.
///
/// `before` is what the index held, for a conversation that its source rewrote. The turns that the
/// rewrite no longer holds stay as a conversation of their own, see [`keep_earlier`], so the rewrite
/// loses nothing that was said.
fn write(
    client: Client,
    found: &Found,
    read: &crate::source::Reading,
    before: Option<&Known>,
) -> Result<(), String> {
    let messages = &read.messages;
    // When the conversation ran, as its own turns say. A source's own metadata is right nearly
    // always, and the turns are right always, so the turns win when there are any.
    let times: Vec<i64> = messages.iter().map(|m| m.at).filter(|t| *t > 0).collect();
    let started = times.iter().copied().min().unwrap_or(found.started);
    let updated = times.iter().copied().max().unwrap_or(found.updated);
    let title = if found.title.is_empty() {
        default_title(messages)
    } else {
        found.title.clone()
    };
    // Claude Code keeps a subagent's turns in the same file as the conversation that started it, so
    // a conversation whose every turn is a sidechain is itself one. Nothing else needs asking.
    let sub = found.sub || (!messages.is_empty() && messages.iter().all(|m| m.sub));

    let client_name = client.name().to_owned();
    let cursor = read.cursor.clone();
    let rewrite = before.is_some_and(|before| before.turns > 0);
    with(move |index| {
        let tx = index.conn.transaction().map_err(|e| e.to_string())?;
        if rewrite {
            keep_earlier(&tx, &client_name, &found.id, messages)?;
        }
        tx.execute(
            "delete from turn where client = ?1 and session = ?2",
            params![client_name, found.id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "insert into session (client, id, title, dir, sub, started, updated, turns, stamp, key, cursor)
             values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             on conflict (client, id) do update set
                title = excluded.title, dir = excluded.dir, sub = excluded.sub,
                started = excluded.started, updated = excluded.updated,
                turns = excluded.turns, stamp = excluded.stamp, key = excluded.key,
                cursor = excluded.cursor",
            params![
                client_name,
                found.id,
                title,
                found.dir,
                sub as i64,
                started,
                updated,
                messages.len() as i64,
                found.stamp,
                found.key,
                cursor
            ],
        )
        .map_err(|e| e.to_string())?;

        let mut insert = tx
            .prepare(
                "insert into turn (text, client, session, ordinal, role, at, sub)
                 values (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .map_err(|e| e.to_string())?;
        for (ordinal, message) in messages.iter().enumerate() {
            insert
                .execute(params![
                    message.text,
                    client_name,
                    found.id,
                    ordinal as i64,
                    message.role.name(),
                    message.at,
                    message.sub as i64
                ])
                .map_err(|e| e.to_string())?;
        }
        drop(insert);
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    })
}

/// Keep the turns that a rewrite of a conversation no longer holds.
///
/// They become a conversation of their own, `<id>@<seconds>`, marked gone, with the old title and
/// "(earlier turns)" after it, numbered from the first. A new id keeps the turn numbers of the current
/// version true to its source, which `read_chat` and the cursors depend on. An old turn counts as kept
/// when a new turn holds its text, so a turn that only grew, as a streamed answer does, is not copied.
fn keep_earlier(
    tx: &rusqlite::Transaction,
    client: &str,
    id: &str,
    now_said: &[crate::source::Message],
) -> Result<(), String> {
    let new: HashSet<&str> = now_said.iter().map(|m| m.text.as_str()).collect();
    let mut lost: Vec<(String, i64, i64, String)> = Vec::new();
    {
        let mut query = tx
            .prepare(
                "select role, at, sub, text from turn where client = ?1 and session = ?2
                 order by cast(ordinal as integer)",
            )
            .map_err(|e| e.to_string())?;
        let old = query
            .query_map(params![client, id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .map_err(|e| e.to_string())?;
        for turn in old {
            let turn: (String, i64, i64, String) = turn.map_err(|e| e.to_string())?;
            let text = turn.3.as_str();
            if !new.contains(text) && !now_said.iter().any(|m| m.text.contains(text)) {
                lost.push(turn);
            }
        }
    }
    if lost.is_empty() {
        return Ok(());
    }
    let at = now();
    let earlier = format!("{id}@{at}");
    let first = lost
        .iter()
        .map(|turn| turn.1)
        .filter(|t| *t > 0)
        .min()
        .unwrap_or(at);
    let last = lost.iter().map(|turn| turn.1).max().unwrap_or(at);
    tx.execute(
        "insert or ignore into session
             (client, id, title, dir, sub, started, updated, turns, stamp, key, cursor, gone)
         select client, ?3,
                case when title = '' then 'earlier turns' else title || ' (earlier turns)' end,
                dir, sub, ?4, ?5, ?6, '', '', '', ?7
         from session where client = ?1 and id = ?2",
        params![client, id, earlier, first, last, lost.len() as i64, at],
    )
    .map_err(|e| e.to_string())?;
    let mut insert = tx
        .prepare(
            "insert into turn (text, client, session, ordinal, role, at, sub)
             values (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .map_err(|e| e.to_string())?;
    for (ordinal, (role, at, sub, text)) in lost.iter().enumerate() {
        insert
            .execute(params![
                text,
                client,
                earlier,
                ordinal as i64,
                role,
                at,
                sub
            ])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// A name for a conversation nobody named: the first thing the person said in it.
fn default_title(messages: &[crate::source::Message]) -> String {
    messages
        .iter()
        .find(|m| m.role == crate::source::Role::User && !m.sub)
        .map(|m| {
            m.text
                .chars()
                .take(80)
                .collect::<String>()
                .replace('\n', " ")
        })
        .unwrap_or_default()
}

/// Mark conversations as gone from their stores since `at`, or as back in them with 0.
pub fn set_gone(keys: &[(String, String)], at: i64) -> Result<(), String> {
    if keys.is_empty() {
        return Ok(());
    }
    let keys = keys.to_vec();
    with(move |index| {
        let tx = index.conn.transaction().map_err(|e| e.to_string())?;
        for (client, id) in &keys {
            tx.execute(
                "update session set gone = ?3 where client = ?1 and id = ?2",
                params![client, id, at],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())
    })
}

/// Write one conversation that was read from somewhere other than a refresh: the archive, when the
/// index did not have it. It is not in its local store, so it is gone from there.
pub fn put(client: Client, found: &Found, read: &crate::source::Reading) -> Result<(), String> {
    write(client, found, read, None)?;
    set_gone(&[(client.name().to_owned(), found.id.clone())], now())
}

/// Mark conversations as archived, with the files the archive holds for them.
pub fn mark_archived(client: &str, ids: &[String], files: &str) -> Result<(), String> {
    set_archived(client, ids, files)
}

/// Take the mark off again, for a move that did not finish.
pub fn unmark_archived(client: &str, ids: &[String]) -> Result<(), String> {
    set_archived(client, ids, "")
}

fn set_archived(client: &str, ids: &[String], files: &str) -> Result<(), String> {
    let (client, ids, files) = (client.to_owned(), ids.to_vec(), files.to_owned());
    with(move |index| {
        let tx = index.conn.transaction().map_err(|e| e.to_string())?;
        for id in &ids {
            tx.execute(
                "update session set archived = ?3 where client = ?1 and id = ?2",
                params![client, id, files],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())
    })
}

/// Write down that a conversation was restored now.
pub fn mark_restored(client: &str, id: &str) -> Result<(), String> {
    let (client, id, at) = (client.to_owned(), id.to_owned(), now());
    with(move |index| {
        index
            .conn
            .execute(
                "update session set restored = ?3 where client = ?1 and id = ?2",
                params![client, id, at],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
}

/// Every file that the index says one client's archive holds.
pub fn archived_files(client: &str) -> Result<HashSet<String>, String> {
    let client = client.to_owned();
    read(move |index| {
        let mut query = index
            .conn
            .prepare("select archived from session where client = ?1 and archived != ''")
            .map_err(|e| e.to_string())?;
        let rows = query
            .query_map([client], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        let mut out = HashSet::new();
        for row in rows {
            for file in row.map_err(|e| e.to_string())?.lines() {
                out.insert(file.to_owned());
            }
        }
        Ok(out)
    })
}

/// The archive files of one conversation, or `None` when it is not archived.
pub fn archived_of(client: &str, id: &str) -> Result<Option<Vec<String>>, String> {
    Ok(row(client, id)?
        .filter(|row| !row.archived.is_empty())
        .map(|row| row.archived.lines().map(str::to_owned).collect()))
}

/// What the index holds about one conversation.
#[derive(Debug, Clone)]
pub struct Row {
    pub title: String,
    pub dir: String,
    pub archived: String,
}

pub fn row(client: &str, id: &str) -> Result<Option<Row>, String> {
    let (client, id) = (client.to_owned(), id.to_owned());
    read(move |index| {
        let found = index.conn.query_row(
            "select title, dir, archived from session where client = ?1 and id = ?2",
            params![client, id],
            |row| {
                Ok(Row {
                    title: row.get(0)?,
                    dir: row.get(1)?,
                    archived: row.get(2)?,
                })
            },
        );
        match found {
            Ok(row) => Ok(Some(row)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    })
}

/// Every turn the index holds for one conversation, in order. This is how an archived conversation
/// is read: the index has its text, and the network is never asked.
pub fn turns(client: &str, id: &str) -> Result<Vec<crate::source::Message>, String> {
    let (client, id) = (client.to_owned(), id.to_owned());
    read(move |index| {
        let mut query = index
            .conn
            .prepare(
                "select role, at, sub, text from turn where client = ?1 and session = ?2
                 order by cast(ordinal as integer)",
            )
            .map_err(|e| e.to_string())?;
        let rows = query
            .query_map(params![client, id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            let (role, at, sub, text) = row.map_err(|e| e.to_string())?;
            out.push(crate::source::Message {
                role: crate::source::Role::named(&role).unwrap_or(crate::source::Role::Tool),
                at,
                sub: sub != 0,
                text,
            });
        }
        Ok(out)
    })
}

/// One search hit: a turn that matched, and where it is.
#[derive(Debug, Clone)]
pub struct Hit {
    pub client: String,
    pub session: String,
    pub title: String,
    pub dir: String,
    pub role: String,
    pub at: i64,
    pub sub: bool,
    pub ordinal: i64,
    /// The matched words with a little of what surrounds them, ready to show.
    pub snippet: String,
    /// Where the conversation's files are when they are not in its store: see [`FILES`].
    pub files: String,
}

/// Where a conversation's files are, as an answer says it: empty while its store has them, `archive`
/// when the archive holds them, and `gone` when nothing does. A gone conversation is read from the
/// index, and so is an archived one.
const FILES: &str =
    "case when session.gone = 0 then '' when session.archived != '' then 'archive' else 'gone' end";

/// What a caller may narrow a search by.
#[derive(Debug, Default, Clone)]
pub struct Wanted {
    /// One client's name, or none for every client.
    pub client: Option<String>,
    /// Only conversations whose directory contains this.
    pub dir: Option<String>,
    /// Only turns at or after this instant, and before it.
    pub since: Option<i64>,
    pub until: Option<i64>,
    /// Whether turns from agents working inside a conversation are included. Off by default: there
    /// are a great many of them and they are rarely what a person means.
    pub sub: bool,
    /// One role's turns only.
    pub role: Option<String>,
    pub limit: usize,
}

/// The conversations the index has not caught up with, read from their sources for one answer.
///
/// A search asks each source what changed since the index read it, reads the new turns of each, and
/// answers from those turns and from the index together. Nothing on this path writes: the fresh turns
/// live in memory for the length of the call, and the index is brought up to date later by a walk of
/// its own. That the fresh turns are the newest is why they come first in an answer.
pub struct Fresh {
    /// The fresh turns, in the same tables as the index, in memory. `None` when nothing changed.
    conn: Option<Connection>,
    /// The conversations read whole: the index's rows for them are left out of this answer, because
    /// everything that was read is what is on disk. A conversation read from a cursor only adds to
    /// them: the index still holds its earlier turns, which this read did not look at.
    replaced: HashSet<(String, String)>,
    /// What this call read and what it left, one sentence for the answer to carry.
    said: String,
}

impl Fresh {
    /// Nothing was read: the index answers alone.
    pub fn none() -> Fresh {
        Fresh {
            conn: None,
            replaced: HashSet::new(),
            said: String::new(),
        }
    }

    /// What this call read, and what it left for the index's own next read. Empty when nothing
    /// changed since the index was built.
    pub fn note(&self) -> &str {
        &self.said
    }
}

/// Put what a caller read out of the sources into the shape a query wants.
///
/// `reads` is one entry per conversation read now: which client it belongs to, the conversation, what
/// was read, and the turn number the read starts at (the turns the index already holds for it, or 0
/// when it holds none). `left` is what this call did not read, one line per reason, said in the note.
pub fn fresh(
    reads: &[(Client, Found, crate::source::Reading, usize, bool)],
    left: &[String],
) -> Result<Fresh, String> {
    let mut said: Vec<String> = Vec::new();
    let mut replaced = HashSet::new();
    let mut turns = 0usize;
    let mut conn = if reads.is_empty() {
        None
    } else {
        let conn =
            Connection::open_in_memory().map_err(|e| format!("no room for the new turns: {e}"))?;
        conn.execute_batch(SCHEMA)
            .map_err(|e| format!("no room for the new turns: {e}"))?;
        Some(conn)
    };

    if let Some(conn) = &mut conn {
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        for (client, found, read, base, whole) in reads {
            let client_name = client.name().to_owned();
            let times: Vec<i64> = read
                .messages
                .iter()
                .map(|m| m.at)
                .filter(|t| *t > 0)
                .collect();
            let started = times.iter().copied().min().unwrap_or(found.started);
            let updated = times.iter().copied().max().unwrap_or(found.updated);
            let sub =
                found.sub || (!read.messages.is_empty() && read.messages.iter().all(|m| m.sub));
            tx.execute(
                "insert into session (client, id, title, dir, sub, started, updated, turns, stamp, key, cursor)
                 values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, '')",
                params![
                    client_name,
                    found.id,
                    found.title,
                    found.dir,
                    sub as i64,
                    started,
                    updated,
                    (*base + read.messages.len()) as i64,
                    found.stamp,
                    found.key
                ],
            )
            .map_err(|e| e.to_string())?;
            let mut insert = tx
                .prepare(
                    "insert into turn (text, client, session, ordinal, role, at, sub)
                     values (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .map_err(|e| e.to_string())?;
            for (position, message) in read.messages.iter().enumerate() {
                insert
                    .execute(params![
                        message.text,
                        client_name,
                        found.id,
                        (base + position) as i64,
                        message.role.name(),
                        message.at,
                        message.sub as i64
                    ])
                    .map_err(|e| e.to_string())?;
            }
            drop(insert);
            if *whole {
                replaced.insert((client_name, found.id.clone()));
            }
            turns += read.messages.len();
        }
        tx.commit().map_err(|e| e.to_string())?;
        said.push(format!(
            "{} new turn{} read from {} conversation{} whose source changed since the index was built.",
            turns,
            if turns == 1 { "" } else { "s" },
            reads.len(),
            if reads.len() == 1 { "" } else { "s" }
        ));
    }
    said.extend(left.iter().cloned());
    Ok(Fresh {
        conn,
        replaced,
        said: said.join(" "),
    })
}

/// Search every indexed turn, and the turns read from the sources for this call.
pub fn search(
    snapshot: &Snapshot,
    query: &str,
    wanted: &Wanted,
    fresh: &Fresh,
) -> Result<Vec<Hit>, String> {
    let match_expression = expression(query)?;
    search_expression(&snapshot.conn, match_expression, wanted, fresh)
}

/// Match each clue within a conversation, while applying filters to every contributing turn.
pub fn find_chats(
    snapshot: &Snapshot,
    query: &str,
    wanted: &Wanted,
    fresh: &Fresh,
) -> Result<Vec<Hit>, String> {
    let terms = expressions(query)?;
    let mut wanted = wanted.clone();
    wanted.limit = 0;
    let mut hits = search_expression(&snapshot.conn, terms[0].clone(), &wanted, fresh)?;
    for term in &terms[1..] {
        let next = search_expression(&snapshot.conn, term.clone(), &wanted, fresh)?;
        let matching: std::collections::HashSet<_> = next
            .iter()
            .map(|hit| (hit.client.clone(), hit.session.clone()))
            .collect();
        hits.retain(|hit| matching.contains(&(hit.client.clone(), hit.session.clone())));
        let retained: std::collections::HashSet<_> = hits
            .iter()
            .map(|hit| (hit.client.clone(), hit.session.clone()))
            .collect();
        hits.extend(
            next.into_iter()
                .filter(|hit| retained.contains(&(hit.client.clone(), hit.session.clone()))),
        );
        if hits.is_empty() {
            break;
        }
    }
    let mut seen = std::collections::HashSet::new();
    hits.retain(|hit| seen.insert((hit.client.clone(), hit.session.clone(), hit.ordinal)));
    Ok(hits)
}

fn search_expression(
    conn: &Connection,
    match_expression: String,
    wanted: &Wanted,
    fresh: &Fresh,
) -> Result<Vec<Hit>, String> {
    // The turns read from the sources are newer than anything the index holds for those
    // conversations, so they come first in the answer.
    let mut hits = match &fresh.conn {
        Some(conn) => query_on(conn, &match_expression, wanted)?,
        None => Vec::new(),
    };
    let from_index = query_on(conn, &match_expression, wanted)?;
    hits.extend(from_index.into_iter().filter(|hit| {
        !fresh
            .replaced
            .contains(&(hit.client.clone(), hit.session.clone()))
    }));
    // A conversation read from a cursor and its index rows can overlap on a turn that was written
    // while the index was being read. What was just read is what is on disk, so it wins.
    let mut seen = HashSet::new();
    hits.retain(|hit| seen.insert((hit.client.clone(), hit.session.clone(), hit.ordinal)));
    if wanted.limit > 0 {
        hits.truncate(wanted.limit);
    }
    Ok(hits)
}

/// One term, against one set of the same tables.
fn query_on(
    conn: &Connection,
    match_expression: &str,
    wanted: &Wanted,
) -> Result<Vec<Hit>, String> {
    let mut query = conn
        .prepare(&format!(
            "select turn.client, turn.session, session.title, session.dir, turn.role, turn.at,
                    turn.sub, turn.ordinal,
                    snippet(turn, 0, '**', '**', ' ... ', 14), {FILES}
             from turn join session on session.client = turn.client and session.id = turn.session
             where turn match ?1
               and (?2 is null or turn.client = ?2)
               and (?3 is null or instr(session.dir, ?3) > 0)
               and (?4 is null or turn.at >= ?4)
               and (?5 is null or turn.at <= ?5)
               and (?6 = 1 or turn.sub = 0)
               and (?7 is null or turn.role = ?7)
             order by bm25(turn)
             limit ?8"
        ))
        .map_err(|e| e.to_string())?;
    let rows = query
        .query_map(
            params![
                match_expression,
                wanted.client,
                wanted.dir,
                wanted.since,
                wanted.until,
                wanted.sub as i64,
                wanted.role,
                if wanted.limit == 0 {
                    -1
                } else {
                    wanted.limit as i64
                }
            ],
            |row| {
                Ok(Hit {
                    client: row.get(0)?,
                    session: row.get(1)?,
                    title: row.get(2)?,
                    dir: row.get(3)?,
                    role: row.get(4)?,
                    at: row.get(5)?,
                    sub: row.get::<_, i64>(6)? != 0,
                    ordinal: row.get(7)?,
                    snippet: row.get(8)?,
                    files: row.get(9)?,
                })
            },
        )
        .map_err(|e| e.to_string())?;
    let mut hits = Vec::new();
    for row in rows {
        hits.push(row.map_err(|e| e.to_string())?);
    }
    Ok(hits)
}

/// Every conversation in the index, newest first.
///
/// A conversation with no readable turns is left out: a session that was started and abandoned, or
/// one whose every turn was the harness talking, is not something anybody is looking for, and it
/// would sit at the top of this list for as long as it was the newest thing there.
pub fn sessions(
    snapshot: &Snapshot,
    client: Option<&str>,
    sub: bool,
    limit: usize,
    fresh: &Fresh,
) -> Result<Vec<Value>, String> {
    let mut out = sessions_on(&snapshot.conn, client, sub, limit)?;
    if let Some(conn) = &fresh.conn {
        // A conversation whose source changed is listed as the source has it now: its name, its
        // directory and its newest turn are the ones on disk, not the ones the index read.
        for row in sessions_on(conn, client, sub, limit)? {
            out.retain(|other| {
                !(other["client"] == row["client"] && other["session"] == row["session"])
            });
            out.push(row);
        }
        out.sort_by(|one, other| other["updated"].as_str().cmp(&one["updated"].as_str()));
    }
    out.truncate(limit);
    Ok(out)
}

/// The conversations one set of the same tables holds, newest first.
fn sessions_on(
    conn: &Connection,
    client: Option<&str>,
    sub: bool,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let mut query = conn
        .prepare(&format!(
            "select client, id, title, dir, sub, started, updated, turns, {FILES} from session
             where (?1 is null or client = ?1) and (?2 = 1 or sub = 0) and turns > 0
             order by updated desc limit ?3"
        ))
        .map_err(|e| e.to_string())?;
    let rows = query
        .query_map(
            params![
                client,
                sub as i64,
                if limit == 0 { -1 } else { limit as i64 }
            ],
            |row| {
                let mut one = json!({
                    "client": row.get::<_, String>(0)?,
                    "session": row.get::<_, String>(1)?,
                    "title": row.get::<_, String>(2)?,
                    "directory": row.get::<_, String>(3)?,
                    "sub": row.get::<_, i64>(4)? != 0,
                    "started": net::tz::format(net::Stamp::from_unix(row.get::<_, i64>(5)?)),
                    "updated": net::tz::format(net::Stamp::from_unix(row.get::<_, i64>(6)?)),
                    "turns": row.get::<_, i64>(7)?,
                });
                let files: String = row.get(8)?;
                if !files.is_empty() {
                    one["files"] = json!(files);
                }
                Ok(one)
            },
        )
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

/// What the index holds, by client. Cheap: a count over the rows that say so.
pub fn counts() -> Result<Value, String> {
    read(|index| {
        let mut query = index
            .conn
            .prepare(
                "select client, count(*), coalesce(sum(turns), 0), coalesce(max(updated), 0),
                        coalesce(sum(archived != '' and gone != 0), 0),
                        coalesce(sum(archived = '' and gone != 0), 0)
                 from session where turns > 0 group by client",
            )
            .map_err(|e| e.to_string())?;
        let rows = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut by_client = serde_json::Map::new();
        let mut total = 0i64;
        for row in rows {
            let (client, sessions, turns, newest, archived, gone) =
                row.map_err(|e| e.to_string())?;
            total += turns;
            by_client.insert(
                client,
                json!({ "sessions": sessions, "turns": turns, "newest": newest,
                        "archived": archived, "gone": gone }),
            );
        }
        Ok(json!({ "turns": total, "by_client": Value::Object(by_client) }))
    })
}

fn total_turns() -> Result<usize, String> {
    read(|index| total_turns_in(&index.conn))
}

fn total_turns_in(conn: &Connection) -> Result<usize, String> {
    conn.query_row("select coalesce(sum(turns), 0) from session", [], |row| {
        row.get::<_, i64>(0)
    })
    .map(|n| n.max(0) as usize)
    .map_err(|e| e.to_string())
}

/// Whether anything has been indexed at all, which is what a first search says when it finds none.
pub fn empty() -> Result<bool, String> {
    total_turns().map(|turns| turns == 0)
}

/// Seconds since the epoch.
pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Turn what somebody typed into something FTS5 will read as they meant it.
///
/// FTS5 reads its own language inside `match`: `AND`, `OR`, `NOT`, `NEAR`, and a `*` for a prefix.
/// None of that is what a person typing a phrase into a search box means, and `-` in the middle of
/// `mcp-rust`, or an unbalanced quote, is a syntax error that answers with a fault rather than with
/// nothing found. So every word is quoted, which says "this is a word", and the words are joined with
/// `AND`, which is what a search box means. The last word keeps a `*`, so a search finds a word
/// somebody is still typing.
fn expression(query: &str) -> Result<String, String> {
    Ok(expressions(query)?.join(" AND "))
}

fn expressions(query: &str) -> Result<Vec<String>, String> {
    let words: Vec<&str> = query
        .split_whitespace()
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .collect();
    if words.is_empty() {
        return Err(
            "that search has no words in it. Give at least one word or number to look for"
                .to_owned(),
        );
    }
    let last = words.len() - 1;
    Ok(words
        .iter()
        .enumerate()
        .map(|(at, word)| {
            // A quote inside a quoted phrase ends it, and the rest is read as syntax. Dropping them
            // keeps the word rather than the punctuation, which is what somebody meant by it. What
            // is left always has a letter or a digit in it, because that is how the words were
            // chosen above.
            let word = word.replace('"', "");
            match at == last {
                true => format!("\"{word}\"*"),
                false => format!("\"{word}\""),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The size is what a person reads, so the unit is one they use and the precision is one they
    /// can act on.
    #[test]
    fn a_size_is_written_the_way_a_person_reads_one() {
        assert_eq!(readable(0), "0 bytes");
        assert_eq!(readable(900), "900 bytes");
        assert_eq!(readable(4096), "4 kB");
        assert_eq!(readable(298_708_992), "284 MB");
        assert_eq!(readable(3_221_225_472), "3.0 GB");
    }

    #[test]
    fn a_search_for_words_is_an_and_of_quoted_terms() {
        assert_eq!(
            expression("socket path").expect("a search"),
            "\"socket\" AND \"path\"*"
        );
    }

    /// The words a person types can hold anything, and FTS5 reads its own language inside `match`. So
    /// a hyphen, a quote and a lone operator all have to come through as words.
    #[test]
    fn punctuation_somebody_typed_is_a_word_and_not_syntax() {
        assert_eq!(expression("mcp-rust").expect("a search"), "\"mcp-rust\"*");
        assert_eq!(
            expression("say \"hi\"").expect("a search"),
            "\"say\" AND \"hi\"*"
        );
        assert_eq!(expression("OR").expect("a search"), "\"OR\"*");
    }

    /// A search with nothing to look for is refused with a sentence, rather than passed to FTS5 to
    /// fail as a syntax error.
    #[test]
    fn a_search_with_no_words_in_it_is_refused() {
        for empty in ["", "   ", "-", "***"] {
            assert!(expression(empty).is_err(), "{empty:?} was accepted");
        }
    }

    /// A refresh that rewrites a conversation and commits while an answer is being put together
    /// changes nothing that the answer sees: its cursors and its rows stay those of one moment.
    /// The file is made here, without `connect`, which would move a real index from the cache
    /// directory.
    #[test]
    fn a_snapshot_keeps_its_view_while_a_refresh_commits() {
        let dir = std::env::temp_dir().join(format!("history-snapshot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let at = dir.join(FILE);
        let writer = Connection::open(&at).unwrap();
        writer.execute_batch("pragma journal_mode=WAL;").unwrap();
        writer.execute_batch(SCHEMA).unwrap();
        writer
            .execute_batch(
                "insert into session (client, id, title, dir, sub, started, updated, turns, stamp,
                                      key, cursor)
                     values ('claude', 'one', '', '', 0, 1, 1, 2, 'before', '', 'offset:100');
                 insert into turn (text, client, session, ordinal, role, at, sub) values
                     ('the first old turn', 'claude', 'one', 0, 'user', 1, 0),
                     ('the second old turn', 'claude', 'one', 1, 'assistant', 1, 0);",
            )
            .unwrap();

        let snapshot = snapshot_on(&at).unwrap();
        writer
            .execute_batch(
                "begin;
                 delete from turn where client = 'claude' and session = 'one';
                 insert into turn (text, client, session, ordinal, role, at, sub)
                     values ('the only new turn', 'claude', 'one', 0, 'user', 2, 0);
                 update session set turns = 1, stamp = 'after', cursor = 'offset:20'
                     where client = 'claude' and id = 'one';
                 commit;",
            )
            .unwrap();

        let wanted = Wanted::default();
        let known = known_on(&snapshot).unwrap();
        let row = &known[&("claude".to_owned(), "one".to_owned())];
        assert_eq!((row.cursor.as_str(), row.turns), ("offset:100", 2));
        let old = query_on(&snapshot, &expression("old").unwrap(), &wanted).unwrap();
        assert_eq!(
            old.iter().map(|hit| hit.ordinal).collect::<Vec<_>>(),
            [0, 1]
        );
        assert!(
            query_on(&snapshot, &expression("new").unwrap(), &wanted)
                .unwrap()
                .is_empty()
        );

        let later = snapshot_on(&at).unwrap();
        assert_eq!(
            query_on(&later, &expression("new").unwrap(), &wanted)
                .unwrap()
                .len(),
            1
        );
        drop((snapshot, later, writer));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
