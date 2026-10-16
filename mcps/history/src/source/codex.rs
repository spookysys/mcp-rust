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
//! Codex is the one of the four that forks: an agent started inside a conversation gets a file of its
//! own, with `parent_thread_id` pointing at the conversation that started it. Those are marked, and
//! they stay out of a search unless somebody asks for them.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{Found, Message, Role, tidy, unix_at};

/// How much of a conversation's start is read to learn what it is called, and enough of it to hold
/// the first thing a person said. The first line alone can be larger than this: Codex writes its own
/// instructions into `session_meta`, and they are long.
const HEAD: u64 = 512 * 1024;

/// Every conversation under one `sessions` directory.
pub(super) fn sessions(root: &Path) -> Result<Vec<Found>, String> {
    if !root.is_dir() {
        return Err(format!("{} is not there", root.display()));
    }
    let mut files = Vec::new();
    for year in dirs(root) {
        for month in dirs(&year) {
            for day in dirs(&month) {
                for entry in fs::read_dir(&day).into_iter().flatten().flatten() {
                    let path = entry.path();
                    if path.extension().is_some_and(|e| e == "jsonl") {
                        files.push(path);
                    }
                }
            }
        }
    }

    let mut found = Vec::new();
    for path in files {
        let Some(meta) = first_event(&path) else {
            // A file with no `session_meta` is not a conversation: it failed before it began. Its
            // name would say nothing about what it was, so it is left out rather than guessed at.
            continue;
        };
        let payload = &meta["payload"];
        let id = payload["id"]
            .as_str()
            .or_else(|| payload["session_id"].as_str())
            .map(str::to_owned)
            .or_else(|| id_from_name(&path))
            .unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let when = payload["timestamp"]
            .as_str()
            .and_then(unix_at)
            .or_else(|| meta["timestamp"].as_str().and_then(unix_at))
            .unwrap_or(0);
        let modified = fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(when);

        found.push(Found {
            id,
            title: first_question(&path),
            dir: payload["cwd"].as_str().unwrap_or_default().to_owned(),
            // A thread started inside another one says which one. That is what a subagent is here.
            sub: payload["parent_thread_id"].as_str().is_some(),
            started: when,
            updated: modified.max(when),
            stamp: format!("{}:{}", modified, when),
            key: path.to_string_lossy().into_owned(),
        });
    }
    Ok(found)
}

/// The directories directly inside one, unsorted: the order a year's months are read in does not
/// matter to anything here.
fn dirs(at: &Path) -> Vec<PathBuf> {
    fs::read_dir(at)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect()
}

/// The id out of `rollout-2026-09-07T23-55-50-<id>.jsonl`, for a file whose own first line is gone.
fn id_from_name(path: &Path) -> Option<String> {
    let name = path.file_stem()?.to_str()?;
    // Everything after the time, which is five dash-separated fields.
    let rest = name.splitn(7, '-').nth(6)?;
    (!rest.is_empty()).then(|| rest.to_owned())
}

/// The `session_meta` line, which is the first one.
fn first_event(path: &Path) -> Option<Value> {
    let file = fs::File::open(path).ok()?;
    let mut line = String::new();
    BufReader::new(file.take(8 * 1024 * 1024))
        .read_line(&mut line)
        .ok()?;
    let value: Value = serde_json::from_str(&line).ok()?;
    (value["type"] == "session_meta").then_some(value)
}

/// A turn whose text is the harness talking to the model rather than a person, or what is left of
/// one once the harness's own blocks are cut away.
///
/// Codex writes its instructions, its permission rules, the environment, its plugin list, and the
/// person's own shell output as turns spoken by the user. A search for anything here must not find
/// the same AGENTS.md in four hundred conversations, and the first one of these in a conversation is
/// not what the conversation is about.
fn spoken(text: &str) -> Option<String> {
    super::as_a_person(text)
}

/// The opening words of the first thing somebody asked, which is what a Codex conversation is called:
/// it never names one.
fn first_question(path: &Path) -> String {
    let Ok(file) = fs::File::open(path) else {
        return String::new();
    };
    for line in BufReader::new(file.take(HEAD)).lines().map_while(Result::ok) {
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let payload = &value["payload"];
        if value["type"] != "response_item" || payload["type"] != "message" {
            continue;
        }
        if payload["role"] != "user" {
            continue;
        }
        let Some(text) = spoken(&text_of(&payload["content"])) else {
            continue;
        };
        return text.replace('\n', " ").chars().take(80).collect();
    }
    String::new()
}

/// Every turn of one conversation, in the order it happened.
pub(super) fn messages(_root: &Path, session: &Found) -> Result<Vec<Message>, String> {
    let path = PathBuf::from(&session.key);
    let file = fs::File::open(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;

    let mut messages = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value["type"] != "response_item" {
            continue;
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
                    _ => continue,
                };
                let text = text_of(&payload["content"]);
                // A turn the user is recorded as having spoken may be the harness speaking: the
                // instructions, the permission rules, the environment, or the person's own shell
                // output. What is left of those is what actually came from a person.
                let text = match role {
                    Role::User => match spoken(&text) {
                        Some(text) => text,
                        None => continue,
                    },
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
            _ => continue,
        };
        if text.is_empty() {
            continue;
        }
        messages.push(Message {
            role,
            at,
            // A forked thread keeps its own file, so every turn in it belongs to the subagent.
            sub: session.sub,
            text: super::capped(text),
        });
    }
    Ok(messages)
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
