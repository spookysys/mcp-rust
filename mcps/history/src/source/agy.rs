//! Reading Agy's history: what was measured, and where each field is.
//!
//! Agy is the Antigravity CLI, and it keeps its conversations differently from the other three. The
//! index is `~/.gemini/antigravity-cli/conversation_summaries.db`, one row per conversation with its
//! name, its step count, its working directory, and when it last changed. The words are in
//! `~/.gemini/antigravity-cli/conversations/<id>.db`, one SQLite file per conversation, whose `steps`
//! table holds one row per turn with the turn itself in a protobuf blob.
//!
//! Nothing on this machine describes that blob: there is no `.proto`, no generated code, and the
//! program is not the one being read. What is written below is what the bytes say, read by walking
//! every step of every conversation on this machine with the reader in `crate::pb`.
//!
//! ## The fields, and how each was settled
//!
//! | where | what | how it was found |
//! |---|---|---|
//! | `steps.step_type` | which kind of turn this is | the column, and the payload repeats it as field 1 |
//! | `5.1.1` | when the turn happened, in seconds since the epoch | the only ascending time in the blob; reads as the day the file was last written |
//! | `14` | a turn spoken by a person | its `19.2` is the prompt, and the same words appear in the next turn's context |
//! | `15` | a turn spoken by the model | its `20.1` is what was said back, and it is what the terminal shows |
//! | `15`'s `20.3` | what the model thought first | prose that argues with itself and never reaches the person; left out |
//! | `15`'s `20.7.2` and `20.7.3` | the tool it called, and with what | the name, then JSON whose keys are `CommandLine`, `AbsolutePath`, and the like |
//! | `132` | what a tool printed | `140.2.1` opens `\nThe command exited with code 0.\nOutput:\n` |
//! | `14`'s `19.12.12` | the directory it ran in | a `file://` URI, agreeing with the one in the index |
//! | `17`, `23`, `101` | an API error, a summary, a message between agents | not conversation, and left out |
//!
//! Two of these are worth stating again, because they are the two a reader of this file would get
//! wrong. `20.1` and not `20.3`: the model's own reasoning is in the blob next to its answer, it is
//! longer than the answer, and it is not anything anybody said. And `19.2` on a `14` and not `19.3`:
//! the second is the same words again inside the context Agy built for the model, and indexing both
//! would make every question in every conversation match twice.
//!
//! A field this machine has never written is not in the table, and there is no way to settle one from
//! here. What is certain is the shape: a field number that is not in the table is skipped, so a new
//! field on a later Agy costs nothing, and the two that carry what was said are read by number.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use super::{Found, Message, Reading, Role, tidy, unix_at};
use crate::pb::Wire;

/// Every conversation the index knows about.
pub(super) fn sessions(dir: &Path) -> Result<Vec<Found>, String> {
    if !dir.is_dir() {
        return Err(format!("{} is not there", dir.display()));
    }
    let mut found = Vec::new();
    let mut listed: Vec<String> = Vec::new();

    let index = dir.parent().map(|p| p.join("conversation_summaries.db"));
    if let Some(index) = index.filter(|p| p.is_file()) {
        let conn = open(&index)?;
        let mut query = conn
            .prepare(
                "select conversation_id, coalesce(title, ''), coalesce(workspace_uris, ''),
                        coalesce(last_modified_time, ''), coalesce(parent_conversation_id, ''),
                        nesting_depth
                 from conversation_summaries",
            )
            .map_err(|e| format!("cannot read {}: {e}", index.display()))?;
        let rows = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .map_err(|e| format!("cannot read {}: {e}", index.display()))?;

        for row in rows {
            let (id, title, uris, modified, parent, depth) =
                row.map_err(|e| format!("cannot read {}: {e}", index.display()))?;
            if id.is_empty() {
                continue;
            }
            let transcript = dir.join(format!("{id}.db"));
            let file_time = match std::fs::metadata(&transcript) {
                Ok(meta) => file_time_of(&meta),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("cannot read {}: {e}", transcript.display())),
            };
            // Agy writes the zero time, `0001-01-01 00:00:00+00:00`, for some conversations. That is
            // no time at all, and read as one it would make a conversation look two thousand years
            // old to every sort and to the archive. The file's own time stands in for it.
            let when = unix_at(&modified).filter(|t| *t > 0).unwrap_or(file_time);
            let changed = format!(
                "{modified}:{}",
                database_stamp(&dir.join(format!("{id}.db")))
            );
            listed.push(id.clone());
            found.push(Found {
                id,
                // The index calls a conversation it was never given a name "None", which is a string
                // and not a name.
                title: match title.trim() {
                    "None" => String::new(),
                    other => other.to_owned(),
                },
                dir: workspace(&uris),
                sub: !parent.is_empty() || depth > 0,
                started: when,
                updated: when,
                stamp: format!("{changed}:{parent}:{depth}"),
                key: String::new(),
            });
        }
    }

    // Every conversation file, including any the index has no row for: a conversation that was
    // started and not yet summarised is still a conversation, and losing it would lose the newest
    // thing on the machine.
    for entry in std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .flatten()
    {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "db") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if listed.iter().any(|seen| seen == id) {
            continue;
        }
        let when = std::fs::metadata(&path)
            .map(|meta| file_time_of(&meta))
            .unwrap_or(0);
        found.push(Found {
            id: id.to_owned(),
            title: String::new(),
            dir: String::new(),
            sub: false,
            started: when,
            updated: when,
            stamp: database_stamp(&path),
            key: String::new(),
        });
    }
    Ok(found)
}

/// When a file last changed, in seconds since the epoch, or 0 when the filesystem cannot say.
fn file_time_of(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The directory out of the index's `workspace_uris`, which is a JSON list of `file://` URIs.
fn workspace(uris: &str) -> String {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(uris) else {
        return String::new();
    };
    items
        .iter()
        .filter_map(Value::as_str)
        .map(|uri| {
            uri.strip_prefix("file://")
                .map(str::to_owned)
                .unwrap_or_else(|| uri.to_owned())
        })
        .next()
        .unwrap_or_default()
}

/// Every turn of one conversation, in the order it happened.
pub(super) fn messages(dir: &Path, session: &Found, from: Option<&str>) -> Result<Reading, String> {
    let path: PathBuf = dir.join(format!("{}.db", session.id));
    if !path.is_file() {
        return Err(format!("{} is not there any more", path.display()));
    }
    let conn = open(&path)?;
    let after = super::row_cursor(from.unwrap_or_default(), "idx");
    let mut query = conn
        .prepare("select step_type, step_payload, idx from steps where idx > ?1 order by idx")
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let rows = query
        .query_map([after], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<Vec<u8>>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;

    let mut messages = Vec::new();
    let mut last = after;
    for row in rows {
        let (kind, payload, idx) =
            row.map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        // The cursor goes past every step this read looked at, even one that said nothing.
        last = last.max(idx);
        // A step with no payload is one Agy wrote a row for and never filled in.
        let Some(payload) = payload else { continue };
        let wire = Wire(&payload);
        let at = wire
            .sub(5)
            .and_then(|meta| meta.sub(1))
            .and_then(|time| time.varint(1))
            .map(|seconds| seconds as i64)
            .filter(|seconds| *seconds > 0)
            .unwrap_or(session.updated);

        // One step can be both: a model turn that said something and then called a tool is two turns
        // here, in the order they happened, because a search wants the words and a search for an
        // error wants the command.
        let mut said: Vec<(Role, String)> = Vec::new();
        match kind {
            14 => push(
                &mut said,
                Role::User,
                wire.sub(19).and_then(|body| body.text(2)),
            ),
            // `20.1` is what the model said. `20.8` is the same text written again, and is read only
            // when the first is empty, which happens on the turns where it said nothing at all.
            15 => {
                let body = wire.sub(20);
                // `20.1` is what the model said. `20.8` is the same text written again, and is read
                // only when the first is empty, which is what happens on a turn where it said
                // nothing at all and only called something.
                let answer = body
                    .as_ref()
                    .and_then(|body| body.text(1))
                    .or_else(|| body.as_ref().and_then(|body| body.text(8)));
                push(&mut said, Role::Assistant, answer);
                if let Some(call) = body.as_ref().and_then(|body| body.sub(7)) {
                    let name = call.text(2).unwrap_or("tool");
                    let arguments = call.text(3).unwrap_or_default();
                    let call = format!("$ {name} {arguments}");
                    push(&mut said, Role::Tool, Some(&call));
                }
            }
            132 => push(
                &mut said,
                Role::Tool,
                wire.sub(140).and_then(|result| result.text(2)),
            ),
            _ => {}
        }

        for (role, text) in said {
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
        cursor: super::row_cursor_of("idx", last),
        // An Agy step is never rewritten, so a read from a cursor is a clean continuation.
        restart: false,
    })
}

/// Keep one thing a step said, when it said anything.
fn push(said: &mut Vec<(Role, String)>, role: Role, text: Option<&str>) {
    let text = tidy(text.unwrap_or_default());
    if !text.is_empty() {
        said.push((role, text));
    }
}

/// Open one of these databases for reading and nothing else.
fn open(db: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("cannot read {}: {e}", db.display()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    Ok(conn)
}

/// SQLite can append new turns to its WAL before it changes the database file.
fn database_stamp(path: &Path) -> String {
    format!(
        "{}:{}",
        super::file_stamp(path),
        super::file_stamp(&PathBuf::from(format!("{}-wal", path.display())))
    )
}
