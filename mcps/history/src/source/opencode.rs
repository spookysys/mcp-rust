//! Reading OpenCode's history, out of the SQLite database it keeps it in.
//!
//! OpenCode holds every session it has ever had in one file, `~/.local/share/opencode/opencode.db`,
//! which is why that file is gigabytes: it is the whole history of the agent, tool output included.
//!
//! Two tables matter here, and the second one is the reason this reader is short:
//!
//! - `session_v2` is a conversation: its id, the directory it ran in, its title, and when it was
//!   created and last changed. `session` is the table before it, and every row of `session` is also a
//!   row of `session_v2`, so only the newer one is read.
//! - `session_message` is one turn, in the order it happened, with the turn's parts already gathered
//!   into the row's JSON. `message` and `part` are the two tables that used to hold the same thing,
//!   split in two; the rows in `session_message` are the ones the agent still writes, and a session
//!   migrated from the old pair is in there too. So one query reads a conversation, and there is no
//!   join and no second schema to keep up with.
//!
//! Nothing here writes, and the database is opened read-only: OpenCode may be running, and its own
//! writer is the only writer this file has.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use super::{Found, Message, Reading, Role, tidy};

/// Open one of these databases for reading and nothing else.
///
/// `SQLITE_OPEN_READ_ONLY` is not a promise about what this code does with it: it is how the file is
/// opened, so a bug here cannot damage the history of a program that is probably running.
pub(super) fn open(db: &Path) -> Result<Connection, String> {
    if db.is_dir() {
        return Err(format!(
            "{} is a directory; this setting wants the `opencode.db` file inside it",
            db.display()
        ));
    }
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|e| format!("cannot read {}: {e}", db.display()))?;
    // The file is usually being written while this runs, and a reader that gives up the moment the
    // writer holds a lock would report an empty history at the worst moment. Waiting briefly is the
    // right answer for a query this small.
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    Ok(conn)
}

/// Whether this database is this client's, named for the person who pointed at the wrong file.
fn schema(conn: &Connection, db: &Path) -> Result<(), String> {
    let table = |name: &str| -> Result<bool, String> {
        conn.query_row(
            "select count(*) from sqlite_master where type = 'table' and name = ?1",
            [name],
            |row| row.get::<_, i64>(0),
        )
        .map(|n| n > 0)
        .map_err(|e| format!("cannot read {}: {e}", db.display()))
    };
    if !table("session_v2")? {
        return Err(format!(
            "{} has no `session_v2` table, so it is not an OpenCode database",
            db.display()
        ));
    }
    if !table("session_message")? {
        return Err(format!(
            "{} has a `session_v2` table but no `session_message` one. This OpenCode is older than \
             the version that gathers each turn into one row, and this daemon does not read the \
             older pair.",
            db.display()
        ));
    }
    Ok(())
}

/// Every conversation in the database.
pub(super) fn sessions(db: &Path) -> Result<Vec<Found>, String> {
    let conn = open(db)?;
    schema(&conn, db)?;
    let mut query = conn
        .prepare(
            "select id, coalesce(parent_id, ''), coalesce(directory, ''), coalesce(title, ''),
                    time_created, time_updated
             from session_v2",
        )
        .map_err(|e| format!("cannot read {}: {e}", db.display()))?;
    let rows = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })
        .map_err(|e| format!("cannot read {}: {e}", db.display()))?;

    let mut found = Vec::new();
    for row in rows {
        let (id, parent, dir, title, created, updated) =
            row.map_err(|e| format!("cannot read {}: {e}", db.display()))?;
        found.push(Found {
            id,
            title,
            dir,
            sub: !parent.is_empty(),
            started: created / 1000,
            updated: updated / 1000,
            stamp: updated.to_string(),
            key: String::new(),
        });
    }
    Ok(found)
}

/// Every turn of one conversation, in the order it happened.
pub(super) fn messages(db: &Path, session: &Found, from: Option<&str>) -> Result<Reading, String> {
    let conn = open(db)?;
    schema(&conn, db)?;
    let after = super::row_cursor(from.unwrap_or_default(), "seq");
    let mut query = conn
        .prepare(
            "select type, data, time_created, seq from session_message
             where session_id = ?1 and seq > ?2 order by seq",
        )
        .map_err(|e| format!("cannot read {}: {e}", db.display()))?;
    let rows = query
        .query_map(rusqlite::params![&session.id, after], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| format!("cannot read {}: {e}", db.display()))?;

    let mut messages = Vec::new();
    let mut last = after;
    for row in rows {
        let (kind, data, created, seq) =
            row.map_err(|e| format!("cannot read {}: {e}", db.display()))?;
        // The cursor goes past every row this read looked at, even one that said nothing: the next
        // read must not walk it again.
        last = last.max(seq);
        let data: Value = match serde_json::from_str(&data) {
            Ok(value) => value,
            // One turn whose JSON will not parse is one turn left out, not a conversation refused.
            Err(_) => continue,
        };
        let at = data["time"]["created"].as_i64().unwrap_or(created) / 1000;
        let parts = match kind.as_str() {
            "user" => vec![(Role::User, tidy(data["text"].as_str().unwrap_or_default()))],
            "assistant" => said_in(&data),
            // `idle`, `system`, `compaction`, `synthetic`, `shell` and the two switches are the
            // agent talking to itself about its own run. None of it is a thing anybody said.
            _ => continue,
        };
        for (role, text) in parts {
            if text.is_empty() {
                continue;
            }
            messages.push(Message {
                role,
                at,
                sub: session.sub,
                text: super::capped(text),
            });
        }
    }
    Ok(Reading {
        messages,
        cursor: super::row_cursor_of("seq", last),
        // Rows that were read are never rewritten by OpenCode, so a read from a cursor is always a
        // clean continuation of what the index holds.
        restart: false,
    })
}

/// What an assistant turn said: its own words, and each command it ran with what came back.
///
/// The parts of one turn become turns of their own, so that a command is a turn with the same role
/// whatever client it came from: a search for an error message somebody half remembers narrows by
/// role, and a client that filed its commands under the model's own words would be missed by it. A
/// command and what it printed stay together, because neither is worth reading without the other.
fn said_in(data: &Value) -> Vec<(Role, String)> {
    let mut said = Vec::new();
    for part in data["content"].as_array().unwrap_or(&Vec::new()) {
        match part["type"].as_str().unwrap_or_default() {
            "text" => {
                let text = tidy(part["text"].as_str().unwrap_or_default());
                if !text.is_empty() {
                    said.push((Role::Assistant, text));
                }
            }
            // The reasoning is the model thinking out loud, in every one of these four. It is not
            // what anybody said to anybody, and there is a great deal of it.
            "reasoning" => {}
            "tool" => {
                if let Some(call) = describe_call(part) {
                    said.push((Role::Tool, call));
                }
            }
            _ => {}
        }
    }
    said
}

/// One tool call: what ran, and what came back.
fn describe_call(part: &Value) -> Option<String> {
    let name = part["name"].as_str().unwrap_or("tool");
    let state = &part["state"];
    let input = match &state["input"] {
        Value::Null => String::new(),
        // A command is one line and reads better as itself than as JSON. Anything else keeps the JSON
        // it came as, because a tool's own arguments are a shape nothing here knows.
        Value::Object(map) if map.contains_key("command") => {
            map["command"].as_str().unwrap_or_default().to_owned()
        }
        other => other.to_string(),
    };
    let output = state["metadata"]["output"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            let parts: Vec<&str> = state["content"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item["text"].as_str())
                        .collect()
                })
                .unwrap_or_default();
            (!parts.is_empty()).then(|| parts.join("\n"))
        })
        .unwrap_or_default();

    let mut call = format!("$ {name} {input}");
    let output = tidy(&output);
    if !output.is_empty() {
        call.push('\n');
        call.push_str(&output);
    }
    Some(call)
}

// ---- what the archive needs ------------------------------------------------------------------------
//
// OpenCode keeps every conversation in one database, so one conversation has no file that History
// can copy. The archive gets one small database per root conversation instead: the rows of the root
// and of every conversation started inside it, from the two tables this reader reads, in the same
// shapes. `sessions` and `messages` above then read that file as they read the whole database.
//
// A root and its children move together, because `opencode session delete` deletes them together.

/// How many bytes of turns each conversation holds, and the conversation it was started inside.
///
/// The database file does not shrink when rows go, and SQLite reuses the free pages for new rows. So
/// the bytes of a conversation's rows are what removing it frees, and that is the size the archive
/// counts.
pub(crate) fn sizes(db: &Path) -> Result<std::collections::HashMap<String, (String, u64)>, String> {
    let conn = open(db)?;
    schema(&conn, db)?;
    let mut query = conn
        .prepare(
            "select s.id, coalesce(s.parent_id, ''),
                    coalesce((select sum(length(m.data)) from session_message m
                              where m.session_id = s.id), 0)
             from session_v2 s",
        )
        .map_err(|e| format!("cannot read {}: {e}", db.display()))?;
    let rows = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| format!("cannot read {}: {e}", db.display()))?;
    let mut out = std::collections::HashMap::new();
    for row in rows {
        let (id, parent, bytes) = row.map_err(|e| format!("cannot read {}: {e}", db.display()))?;
        out.insert(id, (parent, bytes.max(0) as u64));
    }
    Ok(out)
}

/// One root conversation and every conversation started inside it, at any depth. The root is first.
pub(crate) fn tree(db: &Path, root: &str) -> Result<Vec<String>, String> {
    let conn = open(db)?;
    schema(&conn, db)?;
    let mut query = conn
        .prepare(
            "with recursive tree(id) as (
                 select ?1
                 union
                 select s.id from session_v2 s join tree on s.parent_id = tree.id
             )
             select id from tree",
        )
        .map_err(|e| format!("cannot read {}: {e}", db.display()))?;
    let rows = query
        .query_map([root], |row| row.get::<_, String>(0))
        .map_err(|e| format!("cannot read {}: {e}", db.display()))?;
    let mut ids = Vec::new();
    for row in rows {
        ids.push(row.map_err(|e| format!("cannot read {}: {e}", db.display()))?);
    }
    Ok(ids)
}

/// When any of these conversations last changed, as OpenCode records it. The archive reads this
/// before it copies and again before it removes, so a conversation that came back to life in
/// between is left alone.
pub(crate) fn changed(db: &Path, ids: &[String]) -> Result<String, String> {
    let conn = open(db)?;
    schema(&conn, db)?;
    let mut stamps = Vec::new();
    for id in ids {
        let stamp: Option<i64> = conn
            .query_row(
                "select max(coalesce((select max(time_updated) from session_message
                                      where session_id = ?1), 0),
                            coalesce((select time_updated from session_v2 where id = ?1), 0))",
                [id],
                |row| row.get(0),
            )
            .map_err(|e| format!("cannot read {}: {e}", db.display()))?;
        stamps.push(format!("{id}:{}", stamp.unwrap_or(0)));
    }
    Ok(stamps.join(","))
}

/// Write the rows of `ids` into a new database at `out`, in the same two tables.
///
/// The source is attached read-only, so this never writes OpenCode's database. A file left at `out`
/// by an earlier run is replaced.
pub(crate) fn export(db: &Path, ids: &[String], out: &Path) -> Result<(), String> {
    match std::fs::remove_file(out) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot replace {}: {e}", out.display())),
    }
    let conn = Connection::open(out).map_err(|e| format!("cannot make {}: {e}", out.display()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    conn.execute(
        "attach database ?1 as source",
        [format!("file:{}?mode=ro", uri_path(db))],
    )
    .map_err(|e| format!("cannot read {}: {e}", db.display()))?;
    conn.execute_batch("create temp table wanted (id text primary key)")
        .map_err(|e| e.to_string())?;
    for id in ids {
        conn.execute("insert or ignore into wanted (id) values (?1)", [id])
            .map_err(|e| e.to_string())?;
    }
    conn.execute_batch(
        "create table session_v2 as
             select * from source.session_v2 where id in (select id from temp.wanted);
         create table session_message as
             select * from source.session_message where session_id in (select id from temp.wanted);
         detach database source;",
    )
    .map_err(|e| format!("cannot copy out of {}: {e}", db.display()))?;
    Ok(())
}

/// A path as SQLite reads it inside a `file:` URI: the three characters that mean something there
/// are written as escapes, and everything else stays as it is.
fn uri_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23")
}
