//! The four coding agents whose conversations this daemon reads, and the one shape they are read into.
//!
//! Each agent keeps its own history in its own format, and none of them was written for anybody else
//! to read:
//!
//! | client | where it keeps it | shape |
//! |---|---|---|
//! | OpenCode | `~/.local/share/opencode/opencode.db` | SQLite: `session_v2` and `session_message` rows |
//! | Claude Code | `~/.claude/projects/<dir>/<id>.jsonl` | one JSON object per line, one file per session |
//! | Codex | `~/.codex/sessions/<year>/<month>/<day>/rollout-*.jsonl` | the same, with a `session_meta` line first; older files compressed as `.jsonl.zst` |
//! | Agy | `~/.gemini/antigravity-cli/conversations/<id>.db` | SQLite, with each turn a protobuf message |
//!
//! Everything above those four lives on the two types below. A [`Found`] is a conversation as the
//! source describes it before anything is read out of it: who, where, when. A [`Message`] is one turn,
//! with its text already pulled out of whatever nesting the source keeps it in. The index, the search
//! and the reading all work on those two, so adding a fifth agent is one module here and one line in
//! [`Client::ALL`].
//!
//! Two rules hold for every reader here:
//!
//! - **Nothing writes.** These are other programs' files, open read-only, and a daemon that open a
//!   second process's database for writing would be a surprising thing to find on your machine.
//! - **Readers continue from a cursor when a source grows.** Each read returns a [`Reading::cursor`]
//!   that names where it stopped. JSONL readers hold a trailing line without a newline only when it
//!   parses as a complete record; an incomplete final line stays for the next read. When a file shrinks
//!   or its head changes, [`Reading::restart`] tells the caller to read the conversation from the start.

pub mod agy;
pub mod claude;
pub mod codex;
pub mod opencode;

use std::path::{Path, PathBuf};

/// One of the four agents, and everything this daemon knows how to do with its history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    Opencode,
    Claude,
    Codex,
    Agy,
}

/// The most text kept from one turn. A tool in one of these agents can print a whole file, and a
/// single row of a few hundred megabytes would be felt by every later search. What is dropped is named
/// in the text itself, so a reader knows it is looking at the head of something longer.
const LONGEST_TURN: usize = 64 * 1024;

/// Where the tail was cut, as a line a reader can see. Empty when nothing was dropped.
const CUT: &str = "\n\n[... the rest of this turn was not kept]";

impl Client {
    /// Every agent this daemon reads. The order is the order they appear in a status card and on the
    /// settings page.
    pub const ALL: [Client; 4] = [Client::Opencode, Client::Claude, Client::Codex, Client::Agy];

    /// The name this client is addressed by, in settings, on the wire, and on the page.
    pub const fn name(self) -> &'static str {
        match self {
            Client::Opencode => "opencode",
            Client::Claude => "claude",
            Client::Codex => "codex",
            Client::Agy => "agy",
        }
    }

    /// The agent, spelled the way a person writes it.
    pub const fn label(self) -> &'static str {
        match self {
            Client::Opencode => "OpenCode",
            Client::Claude => "Claude Code",
            Client::Codex => "Codex",
            Client::Agy => "Agy (Antigravity)",
        }
    }

    /// How to open one conversation again, with `{id}` standing for the session id. A caller prefixes
    /// the directory. Each line was read from the client's own `--help`.
    pub const fn resume(self) -> &'static str {
        match self {
            // `opencode --session <id>`: `--continue` takes the last one in this directory, and this
            // takes the one you asked for.
            Client::Opencode => "opencode --session {id}",
            Client::Claude => "claude --resume {id}",
            Client::Codex => "codex resume {id}",
            Client::Agy => "agy --conversation {id}",
        }
    }

    /// From the name it is addressed by. `None` for a name no client has.
    pub fn named(name: &str) -> Option<Client> {
        Client::ALL.into_iter().find(|c| c.name() == name)
    }

    /// Where this client usually keeps its history, in the order worth trying.
    ///
    /// The client's own environment variable comes first, because a person who moved the store knows
    /// where it is and the client is what tells them; then the XDG location, then the plain home
    /// directory one, which is where all four of these actually are today. This is only ever a
    /// proposal: whether a candidate is real is decided by [`Client::sessions`], which answers with
    /// what it found inside or with the reason there was nothing.
    pub fn candidates(self) -> Vec<PathBuf> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let xdg = |variable: &str, fallback: &str| -> Option<PathBuf> {
            let base = std::env::var_os(variable)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| home.as_ref().map(|h| h.join(fallback)))?;
            Some(base)
        };

        let mut found: Vec<PathBuf> = Vec::new();
        let mut add = |path: Option<PathBuf>| {
            if let Some(path) = path
                && !found.contains(&path)
            {
                found.push(path);
            }
        };
        match self {
            Client::Opencode => {
                // `XDG_DATA_HOME`, which is what OpenCode itself obeys.
                add(xdg("XDG_DATA_HOME", ".local/share").map(|d| d.join("opencode/opencode.db")));
            }
            Client::Claude => {
                // Claude Code moves the whole of `~/.claude` when `CLAUDE_CONFIG_DIR` is set.
                add(std::env::var_os("CLAUDE_CONFIG_DIR")
                    .filter(|v| !v.is_empty())
                    .map(|d| PathBuf::from(d).join("projects")));
                add(home.as_ref().map(|h| h.join(".claude/projects")));
            }
            Client::Codex => {
                add(std::env::var_os("CODEX_HOME")
                    .filter(|v| !v.is_empty())
                    .map(|d| PathBuf::from(d).join("sessions")));
                add(home.as_ref().map(|h| h.join(".codex/sessions")));
            }
            Client::Agy => {
                add(std::env::var_os("ANTIGRAVITY_HOME")
                    .filter(|v| !v.is_empty())
                    .map(|d| PathBuf::from(d).join("conversations")));
                add(home
                    .as_ref()
                    .map(|h| h.join(".gemini/antigravity-cli/conversations")));
            }
        }
        found
    }

    /// Every conversation this source knows about, in the order it reports them.
    ///
    /// Cheap by contract: this runs on every index refresh and on every detection, so it reads
    /// metadata and never a conversation. It also answers whether the path is this client's store at
    /// all, which is what makes it the check behind autodetection.
    pub fn sessions(self, at: &Path) -> Result<Vec<Found>, String> {
        match self {
            Client::Opencode => opencode::sessions(at),
            Client::Claude => claude::sessions(at),
            Client::Codex => codex::sessions(at),
            Client::Agy => agy::sessions(at),
        }
    }

    /// Every turn of one conversation, in order.
    pub fn messages(self, at: &Path, session: &Found) -> Result<Reading, String> {
        self.messages_from(at, session, None)
    }

    /// What one conversation has to say, from `from` on.
    ///
    /// `None` reads the whole conversation. `Some(cursor)` continues where an earlier read stopped, so
    /// a caller can ask for only what is new since the index was built: that is what makes a search
    /// current without reading gigabytes again.
    pub fn messages_from(
        self,
        at: &Path,
        session: &Found,
        from: Option<&str>,
    ) -> Result<Reading, String> {
        match self {
            Client::Opencode => opencode::messages(at, session, from),
            Client::Claude => claude::messages(at, session, from),
            Client::Codex => codex::messages(at, session, from),
            Client::Agy => agy::messages(at, session, from),
        }
    }
}

/// One read of a conversation: what it said, and where a later read of it starts.
#[derive(Debug, Clone)]
pub struct Reading {
    /// The turns this read found, in the order the source has them.
    pub messages: Vec<Message>,
    /// Where the next read begins, in the source's own terms: a byte offset per file for the two that
    /// keep files, a row number for the two that keep databases. Handed back to [`Client::messages_from`]
    /// it means "after this".
    pub cursor: String,
    /// True when this read could not continue from the cursor at all, because a file it named was
    /// rewritten: what came back is then the whole of that file while the other files continued, and
    /// the turns' positions in the conversation no longer mean what they meant. A caller that already
    /// holds rows for this conversation should leave it to the next whole read rather than merge them.
    pub restart: bool,
}

/// One conversation, as its source describes it before any of it is read.
#[derive(Debug, Clone)]
pub struct Found {
    /// The id this conversation is addressed by, which is also what opens it again: `opencode
    /// --session <id>` and its three siblings take exactly this.
    pub id: String,
    /// What the conversation is called. The client's own title where it keeps one, and otherwise the
    /// opening words of the first thing somebody said in it.
    pub title: String,
    /// The directory the conversation was working in, which is where its resume command is run from.
    pub dir: String,
    /// Whether this conversation is the main one or one an agent started inside it. See the note on
    /// [`Message::sub`].
    pub sub: bool,
    /// When it started, and when it last changed, in seconds since the epoch.
    pub started: i64,
    pub updated: i64,
    /// What says whether the messages need reading again. Each source's own change marker: a row's
    /// own updated time, or the file's size and modification time. Equal stamps mean the messages in
    /// the index are still the ones on disk.
    pub stamp: String,
    /// How the source opens this particular conversation, when an id is not enough: the files that
    /// hold its turns, in the order they happened, one per line.
    ///
    /// Usually one file. Two of the four clients start a new file when a conversation is continued,
    /// and the new one carries the same id and only the turns from where the last one stopped, so a
    /// conversation's turns are the turns of every file that carries its id. The two clients that
    /// keep a conversation in a database have nothing to name here.
    pub key: String,
}

/// One turn of a conversation.
#[derive(Debug, Clone)]
pub struct Message {
    /// Who spoke: `user`, `assistant`, or `tool`. The same three words whatever the source calls them.
    pub role: Role,
    /// When it was said, in seconds since the epoch.
    pub at: i64,
    /// Whether this turn belongs to an agent working inside the conversation rather than to the
    /// person or the agent they are talking to: Claude Code's sidechains, a Codex sub-thread, a
    /// subagent in either of the other two.
    ///
    /// It is a property of a turn and not of a conversation, because Claude Code keeps a subagent's
    /// turns in the same file as the conversation that spawned it.
    pub sub: bool,
    /// What was said, with the parts that are not conversation left out.
    pub text: String,
}

/// Who spoke. Three words for four clients, so a search reads the same whichever agent it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    /// A command an agent ran, or what it printed. The two are one turn because neither is worth
    /// reading without the other, and because both are what a search for an error message wants.
    Tool,
}

impl Role {
    pub const fn name(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }

    pub fn named(name: &str) -> Option<Role> {
        [Role::User, Role::Assistant, Role::Tool]
            .into_iter()
            .find(|r| r.name() == name)
    }
}

/// The files that hold one conversation, in the order its turns happened.
pub(crate) fn files_of(session: &Found) -> impl Iterator<Item = &str> {
    session.key.split('\n').filter(|file| !file.is_empty())
}

/// The same list, joined for [`Found::key`].
pub(crate) fn join_files(files: impl IntoIterator<Item = String>) -> String {
    files.into_iter().collect::<Vec<_>>().join("\n")
}

/// Keep the head of something too long to keep whole, and say that it was cut.
pub(crate) fn capped(text: String) -> String {
    if text.len() <= LONGEST_TURN {
        return text;
    }
    // Cut on a character boundary, so the result is still text a reader can show.
    let mut end = LONGEST_TURN;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{CUT}", &text[..end])
}

/// Trim what a source hands over: an agent's own trailing blank lines are not part of what was said.
pub(crate) fn tidy(text: &str) -> String {
    text.trim_matches(|c: char| c == '\n' || c == '\r' || c == ' ' || c == '\t')
        .to_owned()
}

/// The tags an agent wraps its own words in, so that they can be told apart from a person's.
///
/// Every one of these four sends instructions, permission rules, environment facts and its own
/// notifications to the model as a turn spoken by the user, because to the model that is what they
/// are. To a person reading a transcript they are not, and there is a great deal of them: the same
/// AGENTS.md in every conversation, the same list of plugins, the same timezone.
const HARNESS_TAGS: [&str; 18] = [
    "environment_context",
    "recommended_plugins",
    "user_instructions",
    "permissions",
    "task-notification",
    "bash-input",
    "bash-stdout",
    "bash-stderr",
    "local-command-caveat",
    "command-name",
    "command-message",
    "system-reminder",
    // A picture, which is announced by a tag and left behind as a marker. Whatever the person
    // wrote under it is theirs, and is what is left once both are cut.
    "image",
    "codex_internal_context",
    "in-app-browser-context",
    "user_shell_command",
    "send_user_message_question_reply",
    "turn_aborted",
];

/// The same, for the ones written without a tag around them.
const HARNESS_OPENERS: [&str; 4] = [
    "# AGENTS.md instructions",
    "[Request interrupted",
    "[Image: ",
    "[Image #",
];

/// The one harness block that has a person's own words inside it rather than around it: what was
/// said out loud, which Codex delivers as a delegation with the words in an `<input>`.
const SPOKEN_INTO: &str = "realtime_delegation";

/// What a person said, out of a turn that may open with what the harness said instead.
///
/// `None` when there is nothing of the person in it. A turn that is one harness block and nothing
/// else is not a turn; one that has a person's words after the harness's own is kept without them,
/// which is what an attached picture with a message under it looks like.
pub(crate) fn as_a_person(text: &str) -> Option<String> {
    let mut rest = text.trim();
    while let Some(name) = open_tag(rest) {
        if name == SPOKEN_INTO {
            // The whole of this one is inside it: the harness's own wrapper, and then the words
            // somebody spoke, which are as much theirs as anything they typed.
            let closing = format!("</{SPOKEN_INTO}>");
            let inside = match rest.find(&closing) {
                Some(at) => &rest[..at],
                None => rest,
            };
            return inside_tag(inside, "input");
        }
        if !HARNESS_TAGS.contains(&name) {
            break;
        }
        // A harness block that never closes is the whole turn: there is nothing of a person in it
        // to keep, and guessing where it ended would keep half of it.
        let closing = format!("</{name}>");
        let at = rest.find(&closing)?;
        // The harness block ends and the person goes on; and past it, what is left to look at.
        rest = rest[at + closing.len()..].trim_start();
    }
    while let Some(after) = cut_image_marker(rest) {
        rest = after;
    }
    // A picture that came after the words rather than before them, which is the same marker at the
    // other end of the turn.
    if let Some(start) = rest.rfind("[Image")
        && rest[start..].ends_with(']')
    {
        rest = rest[..start].trim_end();
    }
    if rest.is_empty()
        || HARNESS_OPENERS
            .iter()
            .any(|opener| rest.starts_with(opener))
    {
        return None;
    }
    Some(rest.to_owned())
}

/// What one named tag holds, as text, when it is there and the text is not empty.
fn inside_tag(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = text.find(&open)? + open.len();
    let close = format!("</{tag}>");
    let end = text[start..].find(&close)? + start;
    let inside = text[start..end].trim();
    (!inside.is_empty()).then(|| inside.to_owned())
}

/// The name of the tag this starts with, if it starts with one. `<environment_context>` gives
/// `environment_context`; `<image name=...>` gives `image`.
fn open_tag(text: &str) -> Option<&str> {
    let rest = text.strip_prefix('<')?;
    let end = rest.find(['>', '/', ' '])?;
    let name = &rest[..end];
    (!name.is_empty()).then_some(name)
}

/// What follows a leading `[Image #3]` or `[Image: ...]` marker, or `None` when it does not start
/// with one. An attached picture comes back as a marker and nothing else, and one with a message
/// under it comes back as a marker and then the message.
fn cut_image_marker(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("[Image")?;
    let end = rest.find(']')?;
    Some(rest[end + 1..].trim_start())
}

/// Seconds since the epoch, from an ISO 8601 stamp with a zone on it, as every one of these four
/// writes its times.
pub(crate) fn unix_at(text: &str) -> Option<i64> {
    match net::date::parse_iso(text) {
        Ok(when) => Some(when.instant().unix()),
        Err(_) => None,
    }
}

/// File changes can occur within one second and leave the byte count unchanged.
pub(crate) fn file_stamp(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(meta) => format!("{}:{:?}", meta.len(), meta.modified().ok()),
        Err(_) => "missing".to_owned(),
    }
}

/// Where a JSONL reader stopped: one entry per file it read, keyed by path.
///
/// A file the cursor does not name is one that appeared after that read, such as a continuation file
/// or a subagent's, and is read from its start. The head of each file is carried with its offset so
/// that a file rewritten in place is not read from the middle of somebody else's text.
pub(crate) fn cursor_of(files: &[(String, u64, u64)]) -> String {
    let list: Vec<serde_json::Value> = files
        .iter()
        .map(|(path, at, head)| serde_json::json!({ "path": path, "at": at, "head": head }))
        .collect();
    serde_json::Value::Array(list).to_string()
}

/// What the cursor says about each file it names: how far it was read, and its head then.
pub(crate) fn cursors(from: &str) -> std::collections::HashMap<String, (u64, u64)> {
    let mut known = std::collections::HashMap::new();
    let Ok(serde_json::Value::Array(list)) = serde_json::from_str::<serde_json::Value>(from) else {
        return known;
    };
    for entry in list {
        let (Some(path), Some(at), Some(head)) = (
            entry["path"].as_str(),
            entry["at"].as_u64(),
            entry["head"].as_u64(),
        ) else {
            continue;
        };
        known.insert(path.to_owned(), (at, head));
    }
    known
}

/// One file of a JSONL conversation, read from where the caller left off.
pub(crate) struct Lines {
    /// The complete lines, with the byte offset each one starts at. Every one of these ended with a
    /// newline, so the writer had finished it.
    pub lines: Vec<(u64, String)>,
    /// What is left after the last newline, when the file does not end with one. It may be a line the
    /// writer has not finished. A reader that can read it as a whole record takes it and moves the
    /// cursor past it; a reader that cannot leaves the cursor where it is, so that the next read sees
    /// the line whole.
    pub tail: Option<String>,
    /// Just past the last complete line: where the next read starts when the tail is not taken.
    pub at: u64,
    /// The first bytes of the file, as a number, so a rewrite in place is seen.
    pub head: u64,
    /// True when a cursor named this file and could not be used for it: it was rewritten. What came
    /// back is then the whole file while the rest of the conversation continued.
    pub restarted: bool,
}

/// Read one JSONL file from `from`, which is what a cursor said about it.
///
/// A line the writer has not finished has no newline after it, and is handed back as the tail rather
/// than read as a record. A file that shrank, or whose head changed, was rewritten: it is read from
/// the start, which the caller can tell from `restarted`.
pub(crate) fn lines_after(path: &Path, from: Option<(u64, u64)>) -> Result<Lines, String> {
    let bytes = text_of(path)?;
    let head = digest(&bytes[..bytes.len().min(64)]);
    let (start, restarted) = match from {
        Some((at, known)) if known == head && at <= bytes.len() as u64 => (at as usize, false),
        Some(_) => (0, true),
        None => (0, false),
    };

    let rest = &bytes[start..];
    let mut lines = Vec::new();
    let mut end = 0usize;
    let mut taken = 0usize;
    while taken < rest.len() {
        let Some(newline) = rest[taken..].iter().position(|b| *b == b'\n') else {
            break;
        };
        let line = &rest[taken..taken + newline];
        lines.push((
            start as u64 + taken as u64,
            String::from_utf8_lossy(line).into_owned(),
        ));
        taken += newline + 1;
        end = taken;
    }
    let tail = (taken < rest.len()).then(|| String::from_utf8_lossy(&rest[taken..]).into_owned());

    Ok(Lines {
        lines,
        tail,
        at: start as u64 + end as u64,
        head,
        restarted,
    })
}

/// The first bytes of a file as one number. Not a checksum for anybody's safety: it only has to tell a
/// file that was appended to from one that was rewritten, and both are ours to read either way.
fn digest(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// The ending of a file that a client compressed with zstd. Codex compresses its older conversations.
const ZSTD: &str = ".zst";

/// The name a file has without compression: the name a cursor knows it by. A file that a client
/// compresses later holds the same text, so its cursor still applies.
pub(crate) fn plain(path: &str) -> &str {
    path.strip_suffix(ZSTD).unwrap_or(path)
}

/// A file's text, read from its start. A compressed file is decompressed while it is read, so every
/// byte offset here counts the text, not the compressed bytes.
pub(crate) fn open_text(path: &Path) -> Result<Box<dyn std::io::Read>, String> {
    let file =
        std::fs::File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let file = std::io::BufReader::new(file);
    Ok(match path.to_string_lossy().ends_with(ZSTD) {
        true => Box::new(Zstd::new(file)),
        false => Box::new(file),
    })
}

/// A whole file's text.
fn text_of(path: &Path) -> Result<Vec<u8>, String> {
    if !path.to_string_lossy().ends_with(ZSTD) {
        return std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()));
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut open_text(path)?, &mut bytes)
        .map_err(|e| format!("cannot decompress {}: {e}", path.display()))?;
    Ok(bytes)
}

/// About how many bytes of text a file holds, without reading it. For a compressed file this is the
/// size that its first frame header gives. That is all of it for a file that `zstd` wrote in one frame.
pub(crate) fn text_len(path: &Path) -> Option<u64> {
    let len = std::fs::metadata(path).ok()?.len();
    if !path.to_string_lossy().ends_with(ZSTD) {
        return Some(len);
    }
    let mut decoder = ruzstd::decoding::FrameDecoder::new();
    let file = std::fs::File::open(path).ok()?;
    match decoder.init(std::io::BufReader::new(file)) {
        Ok(()) if decoder.content_size() > 0 => Some(decoder.content_size()),
        _ => Some(len),
    }
}

/// The largest zstd window this daemon accepts. `zstd` writes a small file as one segment whose
/// window is the whole text, so the decoder's default limit of 128 MiB would refuse a large one.
const ZSTD_WINDOW: u64 = 1 << 30;

/// The text of a zstd stream, frame after frame. A stream can hold several frames, and skippable
/// frames that hold no text.
struct Zstd<R> {
    source: R,
    decoder: ruzstd::decoding::FrameDecoder,
    /// Whether a frame is being read.
    open: bool,
}

impl<R: std::io::Read> Zstd<R> {
    fn new(source: R) -> Zstd<R> {
        let mut decoder = ruzstd::decoding::FrameDecoder::new();
        decoder.set_max_window_size(ZSTD_WINDOW);
        Zstd {
            source,
            decoder,
            open: false,
        }
    }
}

impl<R: std::io::Read> std::io::Read for Zstd<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use ruzstd::decoding::BlockDecodingStrategy;
        use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if !self.open {
                match self.decoder.init(&mut self.source) {
                    Ok(()) => self.open = true,
                    // No next frame: the stream ended where a frame could begin.
                    Err(FrameDecoderError::ReadFrameHeaderError(
                        ReadFrameHeaderError::MagicNumberReadError(e),
                    )) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(0),
                    Err(FrameDecoderError::ReadFrameHeaderError(
                        ReadFrameHeaderError::SkipFrame { length, .. },
                    )) => {
                        let skipped = std::io::copy(
                            &mut (&mut self.source).take(u64::from(length)),
                            &mut std::io::sink(),
                        )?;
                        if skipped < u64::from(length) {
                            return Err(std::io::ErrorKind::UnexpectedEof.into());
                        }
                        continue;
                    }
                    Err(e) => return Err(std::io::Error::other(e)),
                }
            }
            while self.decoder.can_collect() == 0 && !self.decoder.is_finished() {
                self.decoder
                    .decode_blocks(&mut self.source, BlockDecodingStrategy::UptoBlocks(1))
                    .map_err(std::io::Error::other)?;
            }
            let read = self.decoder.read(buf)?;
            if read > 0 {
                return Ok(read);
            }
            // This frame is finished and drained. The next one, if there is one, follows it.
            self.open = false;
        }
    }
}

/// Where a reader that walks rows stopped, for the two sources that keep a database: the row number
/// of the last row it read. `after` is `-1` when there is no cursor, which reads every row.
pub(crate) fn row_cursor(from: &str, key: &str) -> i64 {
    serde_json::from_str::<serde_json::Value>(from)
        .ok()
        .and_then(|value| value[key].as_i64())
        .unwrap_or(-1)
}

/// The same, written down after a read.
pub(crate) fn row_cursor_of(key: &str, at: i64) -> String {
    serde_json::json!({ key: at }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The harness sends its instructions as a turn spoken by the user, because to the model that is
    /// what they are. Indexing them would put the same AGENTS.md in every conversation on this
    /// machine, and a search for anything in it would answer with four hundred conversations.
    #[test]
    fn what_the_harness_says_is_not_what_somebody_said() {
        for harness in [
            "# AGENTS.md instructions for /home/you/work\n\n<INSTRUCTIONS>\n# Preferences",
            "# AGENTS.md instructions\n\n<INSTRUCTIONS>\n# Preferences",
            "<environment_context>\n  <current_date>2026-09-08</current_date>\n</environment_context>",
            "<recommended_plugins>\n- Airtable\n</recommended_plugins>",
            "<task-notification>\n<status>completed</status>\n</task-notification>",
            "<bash-stdout></bash-stdout><bash-stderr>Updating...</bash-stderr>",
            "<user_shell_command>\n<command>\ngit pull\n</command>\n<result>\nExit code: 0\n</result>\n</user_shell_command>",
            "<turn_aborted>\nThe user interrupted the previous turn on purpose.\n</turn_aborted>",
            "[Request interrupted by user]",
            "[Image: original 3068x1568, displayed at 2000x1022.]",
        ] {
            assert!(as_a_person(harness).is_none(), "{harness:?} was kept");
        }
    }

    /// Some harness blocks carry the person's words rather than their own: a picture has a message
    /// under it, and a delegation has what was said out loud inside it. Dropping those would drop
    /// the question along with the packaging.
    #[test]
    fn a_message_the_harness_wrapped_is_still_a_message() {
        let said = as_a_person(
            "<image name=[Image #1] path=\"/tmp/shot.png\">  </image> [Image #1] yo check this out [Image #1]",
        );
        assert_eq!(said.as_deref(), Some("yo check this out"));

        let spoken = as_a_person(
            "<realtime_delegation>\n  <input>try the other palette</input>\n  \
             <transcript_delta>user: try the other palette</transcript_delta>\n</realtime_delegation>",
        );
        assert_eq!(spoken.as_deref(), Some("try the other palette"));

        // Harness around a person's words rather than instead of them.
        let after = as_a_person(
            "<in-app-browser-context source=\"ambient-ui-state\">\nnothing to do with the person\n\
             </in-app-browser-context>\n\n## My request:\nlogged in at last",
        );
        assert_eq!(after.as_deref(), Some("## My request:\nlogged in at last"));
    }

    /// An ordinary turn comes back whole, and a turn that only looks like a tag is kept: the tags
    /// above are a named list, not "anything in angle brackets".
    #[test]
    fn an_ordinary_turn_comes_back_whole() {
        assert_eq!(
            as_a_person("  what does the socket do?  ").as_deref(),
            Some("what does the socket do?")
        );
        assert_eq!(
            as_a_person("<div> is the wrong element here").as_deref(),
            Some("<div> is the wrong element here")
        );
    }

    /// A harness block with no closing tag is the whole turn: there is nothing of a person in it to
    /// keep, and guessing where it ended would keep half of it.
    #[test]
    fn an_unclosed_harness_block_is_dropped_whole() {
        assert!(as_a_person("<environment_context> and then nothing").is_none());
    }
}
