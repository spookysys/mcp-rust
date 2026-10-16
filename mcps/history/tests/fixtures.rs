//! Four stores of four clients, written the way each client writes its own.
//!
//! Every test reads one of these rather than the developer's history. Two things make that worth the
//! bother of writing four formats by hand here:
//!
//! - a reader is only proved against the format as it is actually written, so these files carry the
//!   parts that matter - a session row and its turns in OpenCode, a title line and a tool result in
//!   Claude Code, the `session_meta` line and a `developer` message in Codex, and a protobuf blob in
//!   Agy - rather than a shape that happens to parse;
//! - the tests drive the daemon against a store whose content they know, which is what lets them
//!   assert what a search finds and what a read shows.
//!
//! Nothing here is a mock: these are the real formats, written to a scratch directory that the tests
//! point the daemon at through its own settings file.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, params};
use serde_json::json;

/// One scratch tree of stores, with one conversation in each of the four clients.
pub struct Stores {
    pub root: PathBuf,
}

/// What is in the fixtures, so a test can assert against the same words.
pub const OPENCODE_SAID: &str = "how do I make the socket quieter";
pub const OPENCODE_ANSWERED: &str = "you can raise the backlog on the listening socket";
pub const CLAUDE_SAID: &str = "the totals in the report are wrong";
pub const CLAUDE_ANSWERED: &str = "the report sums the wrong column";
pub const CODEX_SAID: &str = "why does the cart reset on power loss";
pub const CODEX_ANSWERED: &str = "the save runs after the reset handler";
pub const AGY_SAID: &str = "which tile palette should the level use";
pub const AGY_ANSWERED: &str = "the dawn palette, for the first three levels";
/// A phrase in a Codex turn from a subagent, which a search must not find unless it is asked.
pub const CODEX_SUB: &str = "guardian review of the proposed action";
/// A phrase in the second file of a Codex conversation that was continued, which is the same
/// conversation as the one the first file holds.
pub const CODEX_CONTINUED: &str = "and after the compaction, does the save survive a brown-out";

/// The directory each client is pointed at, as `clients.json` records it.
impl Stores {
    /// Write all four stores into `root`, and answer with the paths to point the daemon at.
    pub fn build(root: &Path) -> Stores {
        let _ = fs::remove_dir_all(root);
        let stores = Stores {
            root: root.to_path_buf(),
        };
        stores.opencode();
        stores.claude();
        stores.codex();
        stores.agy();
        stores
    }

    pub fn opencode_db(&self) -> PathBuf {
        self.root.join(".local/share/opencode/opencode.db")
    }

    pub fn claude_dir(&self) -> PathBuf {
        self.root.join(".claude/projects")
    }

    pub fn codex_dir(&self) -> PathBuf {
        self.root.join(".codex/sessions")
    }

    pub fn agy_dir(&self) -> PathBuf {
        self.root.join(".gemini/antigravity-cli/conversations")
    }

    /// OpenCode: a session row, and its turns gathered one per row, as the current version writes
    /// them. The pair of tables it migrated from are not here at all, which is the point: this
    /// daemon reads the newer one.
    fn opencode(&self) {
        let at = self.opencode_db();
        fs::create_dir_all(at.parent().expect("a directory")).expect("a directory");
        let conn = Connection::open(&at).expect("a database");
        conn.execute_batch(
            "create table session_v2 (
                 id text primary key, project_id text not null default '', workspace_id text,
                 parent_id text, slug text not null default '', directory text not null,
                 title text, version text not null default '',
                 time_created integer not null, time_updated integer not null);
             create table session_message (
                 id text primary key, session_id text not null, type text not null,
                 seq integer not null, time_created integer not null, time_updated integer not null,
                 data text not null);",
        )
        .expect("the schema");

        // Two conversations, so a test can tell the list apart from one row.
        for (id, title, directory, at) in [
            (
                "ses_fixture_main",
                "Socket tuning",
                "/home/you/work/app",
                1_760_000_000_000i64,
            ),
            (
                "ses_fixture_other",
                "Release checklist",
                "/home/you/work/other",
                1_760_100_000_000,
            ),
        ] {
            conn.execute(
                "insert into session_v2 (id, directory, title, time_created, time_updated)
                 values (?1, ?2, ?3, ?4, ?4)",
                params![id, directory, title, at],
            )
            .expect("a session");
            let said = match id {
                "ses_fixture_main" => OPENCODE_SAID,
                _ => "did we cut the release branch yet",
            };
            let answered = match id {
                "ses_fixture_main" => OPENCODE_ANSWERED,
                _ => "yes, and it is pushed",
            };
            let turns: [(String, String); 2] = [
                (
                    "user".to_owned(),
                    json!({ "text": said, "time": { "created": at } }).to_string(),
                ),
                (
                    "assistant".to_owned(),
                    json!({
                        "agent": "build",
                        "time": { "created": at + 1000 },
                        "content": [
                            { "type": "reasoning",
                              "text": "the socket backlog is not the thing to check" },
                            { "type": "tool", "name": "bash",
                              "state": { "status": "completed",
                                         "input": { "command": "ss -lnt" },
                                         "metadata": { "output": "State Recv-Q Send-Q" } } },
                            { "type": "text", "text": answered },
                        ],
                    })
                    .to_string(),
                ),
            ];
            for (seq, (kind, data)) in turns.iter().enumerate() {
                conn.execute(
                    "insert into session_message (id, session_id, type, seq, time_created,
                                                  time_updated, data)
                     values (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
                    params![
                        format!("msg_{id}_{seq}"),
                        id,
                        kind,
                        seq as i64,
                        at + seq as i64 * 1000,
                        data
                    ],
                )
                .expect("a turn");
            }
            // A turn the agent wrote to itself, which is not part of the conversation.
            conn.execute(
                "insert into session_message (id, session_id, type, seq, time_created, time_updated,
                                              data)
                 values (?1, ?2, 'idle', 9, ?3, ?3, '{\"outcome\": \"succeeded\"}')",
                params![format!("msg_{id}_idle"), id, at],
            )
            .expect("an idle turn");
        }
        drop(conn);
    }

    /// Claude Code: one JSONL file per conversation, with the title written near the end the way the
    /// client rewrites it, and a tool result that arrives as a `user` line.
    fn claude(&self) {
        let at = self.claude_dir().join("-home-you-work-app");
        fs::create_dir_all(&at).expect("a directory");
        let mut lines = vec![
            json_line(&json!({
                "type": "user", "isSidechain": false, "cwd": "/home/you/work/app",
                "sessionId": "claude-fixture", "timestamp": "2026-10-01T09:00:00.000Z",
                "message": { "role": "user", "content": CLAUDE_SAID },
            })),
            json_line(&json!({
                "type": "assistant", "isSidechain": false, "cwd": "/home/you/work/app",
                "sessionId": "claude-fixture", "timestamp": "2026-10-01T09:00:05.000Z",
                "message": { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "the totals come from the summary sheet" },
                    { "type": "tool_use", "name": "Bash", "input": { "command": "awk -F, '{s+=$3}' report.csv" } },
                ] },
            })),
            json_line(&json!({
                "type": "user", "isSidechain": false, "cwd": "/home/you/work/app",
                "sessionId": "claude-fixture", "timestamp": "2026-10-01T09:00:06.000Z",
                "message": { "role": "user", "content": [
                    { "type": "tool_result", "content": [
                        { "type": "text", "text": "1204, which is not what the sheet says" },
                    ] },
                ] },
            })),
            // The harness talking, which is not what anybody said.
            json_line(&json!({
                "type": "user", "isSidechain": false, "isMeta": true,
                "cwd": "/home/you/work/app", "timestamp": "2026-10-01T09:00:07.000Z",
                "message": { "role": "user", "content": "Base directory for this skill: /home/you/.claude/skills/report" },
            })),
            json_line(&json!({
                "type": "assistant", "isSidechain": false, "cwd": "/home/you/work/app",
                "sessionId": "claude-fixture", "timestamp": "2026-10-01T09:00:10.000Z",
                "message": { "role": "assistant", "content": [
                    { "type": "text", "text": CLAUDE_ANSWERED },
                ] },
            })),
            // The name the client gave it, rewritten as the conversation went on.
            json_line(&json!({
                "type": "ai-title", "aiTitle": "Report totals", "sessionId": "claude-fixture",
            })),
        ];
        // A subagent's own transcript, beside the conversation that started it. Its turns belong to
        // the conversation and are marked, so a search leaves them out unless it is asked.
        let under = at.join("claude-fixture/subagents");
        fs::create_dir_all(&under).expect("a directory");
        lines.push(json_line(&json!({
            "type": "assistant", "isSidechain": true, "cwd": "/home/you/work/app",
            "timestamp": "2026-10-01T09:00:08.000Z",
            "message": { "role": "assistant", "content": [
                { "type": "text", "text": "a subagent looked at the sheet and agreed" },
            ] },
        })));
        fs::write(at.join("claude-fixture.jsonl"), lines.join("\n")).expect("a transcript");

        // A second conversation, so the title fallback has something to be wrong about: this one
        // was never named, and its opening words are its name.
        let other = self.claude_dir().join("-home-you-work-other");
        fs::create_dir_all(&other).expect("a directory");
        fs::write(
            other.join("unnamed-fixture.jsonl"),
            [
                json_line(&json!({
                    "type": "user", "isSidechain": false, "cwd": "/home/you/work/other",
                    "timestamp": "2026-10-02T09:00:00.000Z",
                    "message": { "role": "user", "content": [
                        { "type": "text", "text": "where does the deploy script put the logs" },
                    ] },
                })),
                json_line(&json!({
                    "type": "assistant", "isSidechain": false, "cwd": "/home/you/work/other",
                    "timestamp": "2026-10-02T09:00:02.000Z",
                    "message": { "role": "assistant", "content": [
                        { "type": "text", "text": "into /var/log/deploy, one file per run" },
                    ] },
                })),
            ]
            .join("\n"),
        )
        .expect("a transcript");
    }

    /// Codex: `session_meta` first, then the events, with the client's own instructions among them
    /// as a `developer` message and a subagent as a file of its own.
    fn codex(&self) {
        let at = self.codex_dir().join("2026/10/03");
        fs::create_dir_all(&at).expect("a directory");
        let mut lines = vec![
            json_line(&json!({
                "timestamp": "2026-10-03T08:00:00.000Z", "type": "session_meta",
                "payload": {
                    "id": "01a00000-fixture", "session_id": "01a00000-fixture",
                    "timestamp": "2026-10-03T08:00:00.000Z", "cwd": "/home/you/work/cart",
                    "originator": "codex-tui", "source": "cli", "thread_source": "user",
                    "base_instructions": { "text": "You are Codex." },
                },
            })),
            json_line(&json!({
                "timestamp": "2026-10-03T08:00:01.000Z", "type": "response_item",
                "payload": { "type": "message", "role": "developer", "content": [
                    { "type": "input_text", "text": "<skills_instructions>\nA skill is a set of local instructions" },
                ] },
            })),
            json_line(&json!({
                "timestamp": "2026-10-03T08:00:02.000Z", "type": "response_item",
                "payload": { "type": "message", "role": "user", "content": [
                    { "type": "input_text", "text": CODEX_SAID },
                ] },
            })),
            json_line(&json!({
                "timestamp": "2026-10-03T08:00:03.000Z", "type": "response_item",
                "payload": { "type": "custom_tool_call", "id": "ctc_1", "name": "exec",
                             "input": "text(await tools.exec_command({cmd:\"grep -rn reset src\"}))" },
            })),
            json_line(&json!({
                "timestamp": "2026-10-03T08:00:04.000Z", "type": "response_item",
                "payload": { "type": "custom_tool_call_output", "id": "ctco_1",
                             "output": [ { "type": "input_text", "text": "src/main.rs:44: fn reset()" },
                                         { "type": "input_image", "image_url": "data:image/png;base64,AAAA" } ] },
            })),
            json_line(&json!({
                "timestamp": "2026-10-03T08:00:05.000Z", "type": "response_item",
                "payload": { "type": "message", "role": "assistant", "content": [
                    { "type": "output_text", "text": CODEX_ANSWERED },
                ] },
            })),
        ];
        fs::write(
            at.join("rollout-2026-10-03T08-00-00-01a00000-fixture.jsonl"),
            lines.join("\n"),
        )
        .expect("a transcript");

        // The harness's own opening turn, which is one of the things a Codex user message can be:
        // every conversation on the machine opens with the same AGENTS.md otherwise.
        lines.insert(
            2,
            json_line(&json!({
                "timestamp": "2026-10-03T08:00:01.500Z", "type": "response_item",
                "payload": { "type": "message", "role": "user", "content": [
                    { "type": "input_text", "text": "# AGENTS.md instructions for /home/you/work/cart\n\n<INSTRUCTIONS>\n# Preferences" },
                ] },
            })),
        );

        // What a compaction leaves behind: the conversation continued into a second file, carrying
        // the same id, naming the file it continues in `history_base`, and holding only the turns
        // from where that one stopped. The two files are one conversation.
        fs::write(
            at.join("rollout-2026-10-03T09-00-00-01a00000-fixture_01a00003-fixture.jsonl"),
            [
                json_line(&json!({
                    "timestamp": "2026-10-03T09:00:00.000Z", "type": "session_meta",
                    "payload": {
                        "id": "01a00000-fixture", "session_id": "01a00000-fixture",
                        "timestamp": "2026-10-03T09:00:00.000Z", "cwd": "/home/you/work/cart",
                        "thread_source": "user",
                        "history_base": {
                            "thread_id": "01a00000-fixture",
                            "end_ordinal_exclusive": 6,
                            "end_byte_offset": 4096,
                        },
                    },
                })),
                json_line(&json!({
                    "timestamp": "2026-10-03T09:00:01.000Z", "type": "response_item",
                    "payload": { "type": "message", "role": "user", "content": [
                        { "type": "input_text", "text": CODEX_CONTINUED },
                    ] },
                })),
            ]
            .join("\n"),
        )
        .expect("a transcript");

        // A subagent of that conversation: its own file, pointing at the one that started it. What
        // is in it must not be found by an ordinary search.
        fs::write(
            at.join("rollout-2026-10-03T08-01-00-01a00001-fixture.jsonl"),
            [
                json_line(&json!({
                    "timestamp": "2026-10-03T08:01:00.000Z", "type": "session_meta",
                    "payload": {
                        "id": "01a00001-fixture", "session_id": "01a00000-fixture",
                        "parent_thread_id": "01a00000-fixture",
                        "timestamp": "2026-10-03T08:01:00.000Z", "cwd": "/home/you/work/cart",
                        "thread_source": "subagent",
                    },
                })),
                json_line(&json!({
                    "timestamp": "2026-10-03T08:01:01.000Z", "type": "response_item",
                    "payload": { "type": "message", "role": "user", "content": [
                        { "type": "input_text", "text": CODEX_SUB },
                    ] },
                })),
            ]
            .join("\n"),
        )
        .expect("a transcript");
    }

    /// One more Codex conversation, large enough that reading it takes long enough to be caught.
    ///
    /// A test about what happens while a read is running needs a read that is still running a moment
    /// later, and every conversation above this line is read in under a millisecond.
    pub fn a_long_read(&self) {
        let at = self.codex_dir().join("2026/10/05");
        fs::create_dir_all(&at).expect("a directory");
        let mut lines = vec![json_line(&json!({
            "timestamp": "2026-10-05T08:00:00.000Z", "type": "session_meta",
            "payload": {
                "id": "01a00002-fixture", "session_id": "01a00002-fixture",
                "timestamp": "2026-10-05T08:00:00.000Z", "cwd": "/home/you/work/big",
                "thread_source": "user",
            },
        }))];
        for turn in 0..40 {
            let text =
                format!("turn {turn}: ") + &"the same long line again and again ".repeat(3000);
            lines.push(json_line(&json!({
                "timestamp": format!("2026-10-05T08:00:{turn:02}.000Z"),
                "type": "response_item",
                "payload": {
                    "type": "custom_tool_call_output",
                    "id": format!("ctco_big_{turn}"),
                    "output": [{ "type": "input_text", "text": text }],
                },
            })));
        }
        fs::write(
            at.join("rollout-2026-10-05T08-00-00-01a00002-fixture.jsonl"),
            lines.join("\n"),
        )
        .expect("a transcript");
    }

    /// Agy: an index of conversations, and one SQLite file per conversation whose turns are protobuf.
    fn agy(&self) {
        let at = self.agy_dir();
        fs::create_dir_all(&at).expect("a directory");

        let index = Connection::open(
            at.parent()
                .expect("a directory")
                .join("conversation_summaries.db"),
        )
        .expect("a database");
        index
            .execute_batch(
                "create table conversation_summaries (
                     conversation_id text primary key, title text not null default '',
                     preview text not null default '', step_count integer not null default 0,
                     last_modified_time datetime not null, workspace_uris text not null default '',
                     status text not null default '', source text not null default '',
                     project_id text not null default '', agent_name text not null default '',
                     parent_conversation_id text not null default '', nesting_depth integer not null default 0);",
            )
            .expect("the schema");
        index
            .execute(
                "insert into conversation_summaries (conversation_id, title, workspace_uris,
                                                     last_modified_time, source)
                 values ('agy-fixture', 'Palette choice', '[\"file:///home/you/work/level\"]',
                         '2026-10-04 07:30:00.000000000+00:00', 'antigravity-cli')",
                [],
            )
            .expect("a conversation");
        drop(index);

        let conn = Connection::open(at.join("agy-fixture.db")).expect("a database");
        conn.execute_batch(
            "create table steps (idx integer primary key, step_type integer not null default 0,
                                 step_payload blob);",
        )
        .expect("the schema");
        let turns = [
            user_step(AGY_SAID, 1_760_100_000),
            model_step(AGY_ANSWERED, 1_760_100_001),
        ];
        for (idx, payload) in turns.iter().enumerate() {
            conn.execute(
                "insert into steps (idx, step_type, step_payload) values (?1, ?2, ?3)",
                params![idx as i64, payload.0, payload.1],
            )
            .expect("a step");
        }
        drop(conn);
    }
}

/// One `user` step: field 1 the step type, field 5 the time, field 19 the turn, field 19.2 the words.
fn user_step(said: &str, at: u64) -> (i64, Vec<u8>) {
    let mut step = varint(1, 14);
    step.extend_from_slice(&varint(4, 3));
    step.extend_from_slice(&length(5, &time(at)));
    step.extend_from_slice(&length(19, &length(2, said.as_bytes())));
    (14, step)
}

/// One generation step: 20.1 what the model said, 20.3 what it thought, 20.7 a tool call, 20.8 the
/// same answer written again. The reasoning is deliberately distinctive, so a test can prove it was
/// left out.
fn model_step(said: &str, at: u64) -> (i64, Vec<u8>) {
    let call = [
        length(2, b"read_file"),
        length(3, b"/home/you/work/level/palette.rs"),
    ]
    .concat();
    let body = [
        length(1, said.as_bytes()),
        length(3, b"the model thinking out loud"),
        length(7, &call),
        length(8, said.as_bytes()),
    ]
    .concat();
    let mut step = varint(1, 15);
    step.extend_from_slice(&varint(4, 3));
    step.extend_from_slice(&length(5, &time(at)));
    step.extend_from_slice(&length(20, &body));
    (15, step)
}

/// The `5.1` field of a step: a timestamp whose field 1 is the seconds, as every one of them carries.
fn time(at: u64) -> Vec<u8> {
    length(1, &varint(1, at))
}

/// A protobuf varint field: the tag, then the number.
fn varint(field: u32, value: u64) -> Vec<u8> {
    let mut out = varint_bytes(u64::from(field) << 3);
    out.extend_from_slice(&varint_bytes(value));
    out
}

/// A protobuf length-delimited field: the tag, the length, then the bytes.
fn length(field: u32, bytes: &[u8]) -> Vec<u8> {
    let mut out = varint_bytes((u64::from(field) << 3) | 2);
    out.extend_from_slice(&varint_bytes(bytes.len() as u64));
    out.extend_from_slice(bytes);
    out
}

fn varint_bytes(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        out.push(if value == 0 { byte } else { byte | 0x80 });
        if value == 0 {
            return out;
        }
    }
}

/// One line of a JSONL transcript.
fn json_line(value: &serde_json::Value) -> String {
    value.to_string()
}
