//! Reading Codex's history, out of the JSONL files it keeps one conversation per.
//!
//! `~/.codex/sessions/<year>/<month>/<day>/rollout-<when>-<id>.jsonl` is one conversation, and its
//! first line is always a `session_meta` event carrying the id, the directory, and when it started.
//! The lines after it are events, and three kinds of them are the conversation:
//!
//! - `response_item` with `message`: what was said, under a `role`. Codex writes its own instructions
//!   as a `developer` message and re-sends them every turn, so those are skipped - they are the same
//!   paragraphs in every session on the machine, and they would swamp a search.
//! - `response_item` with `custom_tool_call` or `function_call`: a tool being called.
//! - `response_item` with `..._tool_call_output`: what it printed.
//!
//! A tool's output is read from the `text` of its parts. Its parts can also hold an image as base64,
//! which is not text, is enormous, and is not what anybody means by searching a conversation.
//!
//! Codex compresses older files to `rollout-<when>-<id>.jsonl.zst`. A compressed file is read as the
//! text it holds, and a cursor knows it by its name without `.zst`. So a file that Codex compresses
//! after the index read it is not read again.
//!
//! Codex is the one of the four that forks: an agent started inside a conversation gets a file of its
//! own, with `parent_thread_id` pointing at the conversation that started it. Those are marked, and
//! they stay out of a search unless somebody asks for them.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde_json::Value;

use super::{Found, Message, Reading, Role, files_of, join_files, tidy, unix_at};

/// How much of a conversation's start is read to learn what it is called, and enough of it to hold
/// the first thing a person said. The first line alone can be larger than this: Codex writes its own
/// instructions into `session_meta`, and they are long.
const HEAD: u64 = 512 * 1024;

/// Every conversation under one `sessions` directory.
///
/// One conversation can be more than one file. Codex starts a new file when a session is continued
/// after a compaction: the new one carries the same id, names the file it continues in `history_base`,
/// and holds only the turns from where that one stopped. So the files are gathered by id, and what
/// comes back is one conversation per id whose turns are the turns of all of them.
///
/// Reading them as conversations of their own was wrong twice over. The index row for an id was
/// written once per file, so it ended up holding whichever file was read last: a search saw part of
/// the conversation and missed the rest, and which part depended on the order the filesystem listed
/// them in. And every file was newer than the stamp it had just been written under, so the whole
/// conversation - some of them thousands of turns - was read and tokenised again on every walk.
pub(super) fn sessions(root: &Path) -> Result<Vec<Found>, String> {
    if !root.is_dir() {
        return Err(format!("{} is not there", root.display()));
    }
    let mut files = Vec::new();
    for year in dirs(root)? {
        for month in dirs(&year)? {
            for day in dirs(&month)? {
                for entry in
                    fs::read_dir(&day).map_err(|e| format!("cannot read {}: {e}", day.display()))?
                {
                    let path = entry.map_err(|e| e.to_string())?.path();
                    if super::plain(&path.to_string_lossy()).ends_with(".jsonl") {
                        files.push(path);
                    }
                }
            }
        }
    }
    // A file's name begins with the time it was started, so sorting by name puts a conversation's
    // files in the order their turns happened.
    files.sort();
    // While a file is being compressed, both forms exist. The plain one is complete, and the
    // compressed one may not be yet.
    let plain: std::collections::HashSet<PathBuf> = files
        .iter()
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .cloned()
        .collect();
    files.retain(|path| {
        let name = path.to_string_lossy();
        super::plain(&name) == name || !plain.contains(Path::new(super::plain(&name)))
    });

    // Reading a file's head costs far more than a `stat`, and most files have not changed since the
    // last listing. So the heads are kept, by file and its stamp. The lock is held only to copy the
    // map and to put it back, so listings that run at the same time do not wait for each other.
    let known = mcp::lock(&HEADS, "the Codex file heads").clone();
    let mut heads = HashMap::new();
    let mut held: BTreeMap<String, Vec<Part>> = BTreeMap::new();
    for path in files {
        let stamp = super::file_stamp(&path);
        let part = match known.get(&path) {
            Some((before, part)) if *before == stamp => part.clone(),
            _ => Part::of(&path, &stamp),
        };
        heads.insert(path, (stamp, part.clone()));
        let Some(part) = part else {
            // A file with no `session_meta` is not a conversation: it failed before it began. Its
            // name would say nothing about what it was, so it is left out rather than guessed at.
            continue;
        };
        held.entry(part.id.clone()).or_default().push(part);
    }
    *mcp::lock(&HEADS, "the Codex file heads") = heads;

    let mut found = Vec::new();
    for (id, parts) in held {
        let first = &parts[0];
        let when = first.when;
        found.push(Found {
            id,
            // The opening file is where the conversation started, so it is where the first thing
            // somebody asked is. The files after it continue from part way through.
            title: first.asked.clone(),
            dir: first.cwd.clone(),
            // A thread started inside another one says which one. That is what a subagent is here,
            // and a continuation is the same conversation rather than one of those.
            sub: parts.iter().any(|part| part.sub),
            started: when,
            updated: parts.iter().map(|part| part.modified).max().unwrap_or(when),
            stamp: parts
                .iter()
                .map(|part| part.stamp.as_str())
                .collect::<Vec<_>>()
                .join(","),
            key: join_files(
                parts
                    .iter()
                    .map(|part| part.path.to_string_lossy().into_owned()),
            ),
        });
    }
    Ok(found)
}

/// Each file's head as the last listing read it, with the file's stamp then. `None` is a file that
/// is not a conversation.
type Heads = HashMap<PathBuf, (String, Option<Part>)>;

static HEADS: LazyLock<Mutex<Heads>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// One file of a conversation, and what stands in the index for it.
#[derive(Clone)]
struct Part {
    path: PathBuf,
    /// What this file looked like when its head was read, for the change marker of the conversation
    /// it belongs to. Every file of the conversation contributes, so a change to any of them is a
    /// change to all of it.
    stamp: String,
    id: String,
    /// The directory the file says the session ran in.
    cwd: String,
    /// When the session started, from the file's own opening line.
    when: i64,
    /// When the file was last written, and how big it is. Together, what says it has changed.
    modified: i64,
    /// Whether this file belongs to an agent that was started inside another conversation.
    sub: bool,
    /// The opening words of the first thing somebody asked, which is what a Codex conversation is
    /// called: it never names one.
    asked: String,
}

impl Part {
    /// Read one file's opening, and the size of the file it opened.
    ///
    /// One pass, because there is one file and two things wanted from its start. Codex writes its
    /// own instructions into the first line of every session, so this line alone can be half a
    /// megabyte, and reading the file twice to learn two things about it doubled the cost of asking
    /// whether anything had changed.
    fn of(path: &Path, stamp: &str) -> Option<Part> {
        let file = super::open_text(path).ok()?;
        let mut meta: Option<Value> = None;
        let mut asked = String::new();
        for line in BufReader::new(file.take(HEAD))
            .lines()
            .map_while(Result::ok)
        {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if meta.is_none() {
                if value["type"] != "session_meta" {
                    return None;
                }
                meta = Some(value);
                continue;
            }
            if !asked.is_empty() {
                break;
            }
            if value["type"] == "response_item"
                && value["payload"]["type"] == "message"
                && value["payload"]["role"] == "user"
                && let Some(text) = spoken(&text_of(&value["payload"]["content"]))
            {
                asked = text.replace('\n', " ").chars().take(80).collect();
            }
        }
        let meta = meta?;
        let payload = &meta["payload"];
        let id = payload["id"]
            .as_str()
            .or_else(|| payload["session_id"].as_str())
            .map(str::to_owned)
            .or_else(|| id_from_name(path))
            .unwrap_or_default();
        if id.is_empty() {
            return None;
        }
        let when = payload["timestamp"]
            .as_str()
            .and_then(unix_at)
            .or_else(|| meta["timestamp"].as_str().and_then(unix_at))
            .unwrap_or(0);
        let written = fs::metadata(path).ok()?;
        let modified = written
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(when);
        Some(Part {
            path: path.to_path_buf(),
            stamp: stamp.to_owned(),
            id,
            cwd: payload["cwd"].as_str().unwrap_or_default().to_owned(),
            when,
            modified,
            sub: payload["parent_thread_id"].as_str().is_some(),
            asked,
        })
    }
}

/// The directories directly inside one, unsorted: the order a year's months are read in does not
/// matter to anything here.
fn dirs(at: &Path) -> Result<Vec<PathBuf>, String> {
    fs::read_dir(at)
        .map_err(|e| format!("cannot read {}: {e}", at.display()))?
        .map(|entry| entry.map(|entry| entry.path()).map_err(|e| e.to_string()))
        .filter(|entry| entry.as_ref().map_or(true, |path| path.is_dir()))
        .collect()
}

/// The id out of `rollout-2026-09-07T23-55-50-<id>.jsonl`, for a file whose own first line is gone.
fn id_from_name(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let name = super::plain(name).strip_suffix(".jsonl")?;
    // Everything after the time, which is five dash-separated fields.
    let rest = name.splitn(7, '-').nth(6)?;
    (!rest.is_empty()).then(|| rest.to_owned())
}

/// A turn whose text is the harness talking to the model rather than a person, or what is left of
/// one once the harness's own blocks are cut away.
///
/// Codex writes its instructions, its permission rules, the environment, its plugin list, and the
/// person's own shell output as turns spoken by the user. A search must not find the same AGENTS.md
/// in four hundred conversations, and the first of those in a conversation is not what the
/// conversation is about.
fn spoken(text: &str) -> Option<String> {
    super::as_a_person(text)
}

/// Every turn of one conversation, in the order it happened.
///
/// A conversation can be several files, and they are in the order their turns happened, so reading
/// them one after another is reading the conversation. A turn is repeated at the boundary between
/// two of them - the file that continues repeats the last thing the one before it recorded - and
/// that repeated turn is the compaction record, which is not a turn and is skipped anyway.
///
/// `from` is where an earlier read stopped. Every file whose head and length still match what the
/// cursor says is read from its offset, so a caller that only wants what is new reads the new lines.
pub(super) fn messages(
    _root: &Path,
    session: &Found,
    from: Option<&str>,
) -> Result<Reading, String> {
    let known = super::cursors(from.unwrap_or_default());
    let mut messages = Vec::new();
    let mut entries = Vec::new();
    let mut restart = false;
    for file in files_of(session) {
        let before = known.get(super::plain(file)).copied();
        let lines = super::lines_after(Path::new(file), before)?;
        // A file the cursor named that had to be read from its start was rewritten in place: what is
        // in the index for this conversation no longer lines up with what is on disk.
        if before.is_some() && lines.restarted {
            restart = true;
        }
        for (_, line) in &lines.lines {
            if let Some(message) = turn_of(line, session) {
                messages.push(message);
            }
        }
        let mut at = lines.at;
        if let Some(tail) = &lines.tail {
            // A line with no newline after it may be one the writer has not finished. What reads as a
            // whole record is taken and the cursor goes past it; anything else is left for the next
            // read, which sees the line complete.
            if serde_json::from_str::<Value>(tail).is_ok() {
                if let Some(message) = turn_of(tail, session) {
                    messages.push(message);
                }
                at += tail.len() as u64;
            }
        }
        entries.push((super::plain(file).to_owned(), at, lines.head));
    }
    Ok(Reading {
        messages,
        cursor: super::cursor_of(&entries),
        restart,
    })
}

/// One turn of a conversation out of one line of its file, or nothing when the line is not a turn.
fn turn_of(line: &str, session: &Found) -> Option<Message> {
    let value = serde_json::from_str::<Value>(line).ok()?;
    if value["type"] != "response_item" {
        return None;
    }
    let payload = &value["payload"];
    let at = value["timestamp"]
        .as_str()
        .and_then(unix_at)
        .unwrap_or(session.updated);
    let kind = payload["type"].as_str().unwrap_or_default();
    let (role, text) = match kind {
        "message" => {
            let role = match payload["role"].as_str().unwrap_or_default() {
                "user" => Role::User,
                "assistant" => Role::Assistant,
                // `developer` is Codex's own instructions, repeated in every session.
                _ => return None,
            };
            let text = text_of(&payload["content"]);
            // A turn the user is recorded as having spoken may be the harness speaking: the
            // instructions, the permission rules, the environment, or the person's own shell
            // output. What is left of those is what actually came from a person.
            let text = match role {
                Role::User => spoken(&text)?,
                _ => text.trim().to_owned(),
            };
            (role, text)
        }
        "custom_tool_call" | "function_call" => {
            let name = payload["name"].as_str().unwrap_or("tool");
            let arguments = payload["input"]
                .as_str()
                .or_else(|| payload["arguments"].as_str())
                .unwrap_or_default();
            (Role::Tool, tidy(&format!("$ {name} {arguments}")))
        }
        "custom_tool_call_output" | "function_call_output" => {
            (Role::Tool, tidy(&text_of(&payload["output"])))
        }
        // `reasoning` is the model thinking, and `compaction` is an encrypted blob of history.
        _ => return None,
    };
    if text.is_empty() {
        return None;
    }
    Some(Message {
        role,
        at,
        // A forked thread keeps its own file, so every turn in it belongs to the subagent.
        sub: session.sub,
        text: super::capped(text),
    })
}

/// The text of a `content` or an `output`, which is a list of typed parts. The parts that are not
/// text are named rather than silently dropped, so a reader can see that a picture was there.
fn text_of(parts: &Value) -> String {
    let Some(items) = parts.as_array() else {
        return parts.as_str().unwrap_or_default().to_owned();
    };
    let mut out = Vec::new();
    for item in items {
        if let Some(text) = item["text"].as_str() {
            out.push(text.to_owned());
        } else if item["type"].as_str() == Some("input_image") {
            out.push("[a picture]".to_owned());
        }
    }
    out.join("\n")
}
