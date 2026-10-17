//! Reading Claude Code's history, out of the JSONL files it keeps one conversation per.
//!
//! `~/.claude/projects/<the directory the session ran in, with the slashes turned into dashes>/`
//! holds one `<session-id>.jsonl` per conversation, and every line of that file is one event as JSON.
//! Four kinds of line matter:
//!
//! - `user` and `assistant` are the turns. Their `message.content` is either a string or a list of
//!   blocks, and the blocks are what say whether a turn is words, a tool being called, or what a tool
//!   printed - Claude Code writes a tool's result as a `user` line, which is why both types are read
//!   the same way and the block decides.
//! - `ai-title` is the name the client gave the conversation, and `custom-title` the name a person
//!   gave it. Both are written again whenever they change, and the last one in the file is the one in
//!   force, so the file is read from its end for these rather than from its beginning.
//!
//! Every line carries `cwd`, `sessionId`, a `timestamp`, and `isSidechain`. The last one is why a
//! subagent's turns are marked rather than left out: they are lines in the same file as the
//! conversation that spawned them.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{Found, Message, Reading, Role, files_of, join_files, tidy, unix_at};

/// How much of a file's end is read for its title and its directory, and how much of its beginning
/// when neither is there. A conversation can be hundreds of megabytes of tool output, and none of
/// that is needed to learn what it is called.
const TAIL: u64 = 128 * 1024;
const HEAD: u64 = 128 * 1024;

/// Every conversation under one `projects` directory.
///
/// One conversation can be more than one file here too: Claude Code writes the conversation into the
/// directory of the project it started in, and a session that was moved to another directory - which
/// the client records as `relocatedCwd` - leaves a file in each. The files are gathered by the id
/// they share, and the turns of the conversation are the turns of all of them, for the same two
/// reasons as Codex above: half a conversation is not searchable, and a stamp that never settles
/// means reading it again on every walk.
pub(super) fn sessions(root: &Path) -> Result<Vec<Found>, String> {
    if !root.is_dir() {
        return Err(format!("{} is not there", root.display()));
    }
    let mut files = Vec::new();
    let projects =
        fs::read_dir(root).map_err(|e| format!("cannot read {}: {e}", root.display()))?;
    for project in projects {
        let project = project.map_err(|e| format!("cannot read {}: {e}", root.display()))?;
        if !project.path().is_dir() {
            // A `memory` file sits among the project directories. It is not one.
            continue;
        }
        let inside = match fs::read_dir(project.path()) {
            Ok(inside) => inside,
            Err(e) => return Err(format!("cannot read {}: {e}", project.path().display())),
        };
        for entry in inside {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.extension().is_some_and(|e| e == "jsonl") {
                files.push(path);
            }
        }
    }

    let mut held: BTreeMap<String, Vec<Part>> = BTreeMap::new();
    for path in files {
        let Some(id) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
            continue;
        };
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        held.entry(id).or_default().push(Part {
            path,
            len: meta.len(),
            modified,
        });
    }

    let mut found = Vec::new();
    for (id, mut parts) in held {
        // The file written last is the one the client is still writing into, so it is the one whose
        // name and directory are current.
        parts.sort_by(|a, b| (a.modified, &a.path).cmp(&(b.modified, &b.path)));
        let newest = parts.last().expect("a conversation has a file");
        let (title, dir) = describe(&newest.path, newest.len);
        let title = match title.is_empty() {
            // A conversation the newest file never named may have been named in the file before it.
            true => parts
                .iter()
                .rev()
                .map(|part| describe(&part.path, part.len).0)
                .find(|name| !name.is_empty())
                .unwrap_or_default(),
            false => title,
        };
        found.push(Found {
            id,
            title,
            dir,
            // Whether a conversation is a subagent's is decided by the turns read out of it: a file
            // whose every line is a sidechain is one, and most are not.
            sub: false,
            started: parts.iter().map(|part| part.modified).min().unwrap_or(0),
            updated: newest.modified,
            stamp: parts.iter().map(Part::stamp).collect::<Vec<_>>().join(","),
            key: join_files(
                parts
                    .iter()
                    .map(|part| part.path.to_string_lossy().into_owned()),
            ),
        });
    }
    Ok(found)
}

/// One file of a conversation, and what stands in the index for it.
struct Part {
    path: PathBuf,
    len: u64,
    modified: i64,
}

impl Part {
    /// What this file looks like now, for the change marker of the conversation it belongs to. The
    /// subagent transcripts beside it are part of the same file's contribution, because a subagent's
    /// turns are turns of this conversation.
    fn stamp(&self) -> String {
        format!("{}:{}", super::file_stamp(&self.path), under_it(&self.path))
    }
}

/// The subagent transcripts that belong to one conversation's file, in a stable order.
///
/// Claude Code keeps a subagent's turns in files of its own, under
/// `<session id>/subagents/agent-<id>.jsonl` beside the conversation that started it. They are the
/// same conversation to a reader: a subagent was asked something in the middle of it and answered
/// there, and a search that could not see that would be missing where a great deal of the work
/// happened. Their turns are marked, and the search leaves marked turns out unless it is asked.
fn subagent_files(file: &Path) -> Vec<PathBuf> {
    let mut beside = file.to_path_buf();
    beside.set_extension("");
    let dir = beside.join("subagents");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    // A directory's own order is whatever the filesystem says. Sorting by name makes the stamp
    // below the same on two reads of the same files.
    files.sort();
    files
}

/// What the subagent transcripts beside one file look like now, for the change marker.
fn under_it(file: &Path) -> String {
    subagent_files(file)
        .iter()
        .map(|sub| format!("{}:{}", sub.display(), super::file_stamp(sub)))
        .collect::<Vec<_>>()
        .join(",")
}

/// What a conversation is called and where it ran, read from the end of the file and then its start.
fn describe(path: &Path, size: u64) -> (String, String) {
    let mut seen = Named::default();
    // The end is read first, because both names are rewritten as the conversation goes on: the client
    // names it once it understands it, and a person renames it whenever. The head is read only when
    // neither name is anywhere, and it is read for the fallback name alone.
    if let Some(chunk) = read_chunk(path, size, true) {
        seen.scan(&chunk);
    }
    let dir = seen.dir(path);

    let title = if !seen.person.is_empty() {
        seen.person
    } else if !seen.generated.is_empty() {
        seen.generated
    } else if !seen.agent.is_empty() {
        seen.agent
    } else {
        first_words(path)
    };
    // A title of the literal word "None" is what the client writes for a conversation it never named.
    let title = match title.trim() {
        "" | "None" => String::new(),
        other => other.to_owned(),
    };
    (title, dir)
}

/// The names and the directory one chunk of a conversation holds.
#[derive(Default)]
struct Named {
    /// What the client called it, what a person called it, and what an agent in it called itself.
    generated: String,
    person: String,
    agent: String,
    /// The directory from an ordinary line, and from a line saying the session was moved.
    cwd: String,
    relocated: String,
}

impl Named {
    /// Read one chunk, keeping the last of everything it holds. Every one of these is rewritten as a
    /// conversation goes on, so within a chunk the last line is the one in force.
    fn scan(&mut self, chunk: &str) {
        for line in chunk.lines() {
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if let Some(text) = value["aiTitle"].as_str() {
                self.generated = text.to_owned();
            }
            if let Some(text) = value["customTitle"].as_str() {
                self.person = text.to_owned();
            }
            if let Some(text) = value["agentName"].as_str() {
                self.agent = text.to_owned();
            }
            if let Some(text) = value["relocatedCwd"].as_str() {
                self.relocated = text.to_owned();
            }
            if self.cwd.is_empty()
                && let Some(text) = value["cwd"].as_str()
            {
                self.cwd = text.to_owned();
            }
        }
    }

    /// Where the conversation ran: where it was moved to, and otherwise where it started.
    fn dir(&self, path: &Path) -> String {
        if !self.relocated.is_empty() {
            return self.relocated.clone();
        }
        if !self.cwd.is_empty() {
            return self.cwd.clone();
        }
        dir_from_any_line(path)
    }
}

/// The last `cwd` in the file, for a conversation whose tail held none. Reads the head only, which is
/// enough: every line carries the directory.
fn dir_from_any_line(path: &Path) -> String {
    let Ok(file) = fs::File::open(path) else {
        return String::new();
    };
    for line in BufReader::new(file)
        .take(HEAD)
        .lines()
        .map_while(Result::ok)
    {
        if let Ok(value) = serde_json::from_str::<Value>(&line)
            && let Some(cwd) = value["cwd"].as_str()
        {
            return cwd.to_owned();
        }
    }
    String::new()
}

/// The opening words of the first thing somebody said, for a conversation the client never named.
fn first_words(path: &Path) -> String {
    let Ok(file) = fs::File::open(path) else {
        return String::new();
    };
    for line in BufReader::new(file)
        .take(HEAD)
        .lines()
        .map_while(Result::ok)
    {
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value["type"] != "user" || value["isSidechain"] == true || value["isMeta"] == true {
            continue;
        }
        // The first block spoken as the person, which is not the same as the first block: a line can
        // open with the system's own reminder about what has changed.
        for (role, text) in blocks_of("user", &value["message"]["content"]) {
            if role != Role::User {
                continue;
            }
            return text.chars().take(80).collect();
        }
    }
    String::new()
}

/// A slice from one end of the file, or `None` when it cannot be read.
fn read_chunk(path: &Path, size: u64, from_end: bool) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    if from_end {
        file.seek(SeekFrom::Start(size.saturating_sub(TAIL))).ok()?;
    }
    let mut bytes = Vec::new();
    file.take(if from_end { TAIL } else { HEAD })
        .read_to_end(&mut bytes)
        .ok()?;
    // A chunk cut out of the middle of a file starts and ends mid-character as often as not, so the
    // bytes are read lossily and the first line is dropped: a half line is not a line.
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Some(match from_end {
        true if size > TAIL => text
            .split_once('\n')
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or(text),
        _ => text,
    })
}

/// Every turn of one conversation, in the order it happened.
///
/// A conversation can be more than one file, and its subagent transcripts are more files again. All
/// of them are merged by their times, so a subagent's answer lands where it happened rather than
/// after the conversation it was working in.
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
        let own = PathBuf::from(file);
        // The conversation's own file, and then the files of the agents it started, which are read
        // after it and marked as theirs.
        let mut parts = vec![(file.to_owned(), false)];
        parts.extend(
            subagent_files(&own)
                .into_iter()
                .map(|sub| (sub.display().to_string(), true)),
        );
        for (path, sub) in parts {
            let before = known.get(&path).copied();
            let lines = super::lines_after(Path::new(&path), before)?;
            if before.is_some() && lines.restarted {
                restart = true;
            }
            for (_, line) in &lines.lines {
                messages.extend(turns_of_line(line, session, sub));
            }
            let mut at = lines.at;
            if let Some(tail) = &lines.tail {
                // A line with no newline after it may be one the writer has not finished. What reads
                // as a whole record is taken; anything else is left for the next read.
                if serde_json::from_str::<Value>(tail).is_ok() {
                    messages.extend(turns_of_line(tail, session, sub));
                    at += tail.len() as u64;
                }
            }
            entries.push((path, at, lines.head));
        }
    }
    // Stable, so turns that share a second keep the order their files had them in.
    messages.sort_by_key(|message| message.at);
    Ok(Reading {
        messages,
        cursor: super::cursor_of(&entries),
        restart,
    })
}

/// Every turn in one JSONL line: usually one, and one per block that said something.
fn turns_of_line(line: &str, session: &Found, sub: bool) -> Vec<Message> {
    let mut messages = Vec::new();
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return messages;
    };
    let kind = value["type"].as_str().unwrap_or_default();
    if kind != "user" && kind != "assistant" {
        return messages;
    }
    // A line the client itself marks as meta is one it wrote for its own bookkeeping: an
    // attached picture's placeholder, the body of a skill it just loaded, a note about a
    // command somebody ran. None of it is part of the conversation.
    if value["isMeta"] == true {
        return messages;
    }
    let at = value["timestamp"]
        .as_str()
        .and_then(unix_at)
        .unwrap_or(session.updated);
    let blocks = &value["message"]["content"];

    // A turn's blocks become one message per block that said something, in the order they are in
    // the line. Keeping them together would read better and search worse: a search hit wants the
    // one block it matched, and a block is where a command and its output already live.
    for (role, text) in blocks_of(kind, blocks) {
        if text.is_empty() {
            continue;
        }
        messages.push(Message {
            role,
            at,
            sub: sub || value["isSidechain"] == true,
            text: super::capped(text),
        });
    }
    messages
}

/// The text blocks of one `message.content`, as turns.
///
/// `kind` is the line's own type, which is what says whether a `text` block was spoken by a person
/// or by the model: the blocks themselves carry no such thing, and a block that is words is only
/// distinguishable that way. A `text` block on a `user` line can also be the harness rather than the
/// person - a reminder, a notification, the output of a command somebody ran in the terminal - so it
/// goes through [`super::as_a_person`] as well.
fn blocks_of(kind: &str, blocks: &Value) -> Vec<(Role, String)> {
    let mut out = Vec::new();
    let items: Vec<&Value> = match blocks {
        Value::Array(items) => items.iter().collect(),
        Value::Null => return out,
        // An older line holds the text as a plain string rather than as a list of blocks.
        other => vec![other],
    };
    for block in items {
        if let Some(text) = block.as_str() {
            if let Some(text) = words(kind, text) {
                out.push((
                    if kind == "user" {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    text,
                ));
            }
            continue;
        }
        let text = match block["type"].as_str().unwrap_or_default() {
            "text" => match words(kind, block["text"].as_str().unwrap_or_default()) {
                Some(text) => text,
                None => continue,
            },
            // A command, and the result that came back as its own `user` line. Both are kept: the
            // result is where an error message is, and the call is what says what produced it.
            "tool_use" => {
                let name = block["name"].as_str().unwrap_or("tool");
                let input = &block["input"];
                let input = match input {
                    Value::Null => String::new(),
                    Value::Object(map) if map.contains_key("command") => {
                        map["command"].as_str().unwrap_or_default().to_owned()
                    }
                    other => other.to_string(),
                };
                tidy(&format!("$ {name} {input}"))
            }
            "tool_result" => tidy(&text_of(&block["content"])),
            // `thinking` is the model reasoning, which is not what anybody said to anybody.
            _ => String::new(),
        };
        let role = match block["type"].as_str().unwrap_or_default() {
            "tool_use" | "tool_result" => Role::Tool,
            _ if kind == "user" => Role::User,
            _ => Role::Assistant,
        };
        if !text.is_empty() {
            out.push((role, text));
        }
    }
    out
}

/// Words from a block, when they are words at all: a `user` line's text may be the harness talking.
fn words(kind: &str, text: &str) -> Option<String> {
    match kind {
        "user" => super::as_a_person(text),
        _ => {
            let text = tidy(text);
            (!text.is_empty()).then_some(text)
        }
    }
}

/// The words in a `content` that is either a string or a list of blocks, which is how Claude Code
/// writes both a turn and a tool's result.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                if let Some(text) = item.as_str() {
                    return Some(text.to_owned());
                }
                item["text"].as_str().map(str::to_owned)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}
