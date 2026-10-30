//! The room: the seats, the events, and the file that remembers the events.
//!
//! One lock and one condition variable hold all of it. A tool takes the lock, changes what it must,
//! writes one event, and wakes the waiters. Every push to another seat is sent after the lock is
//! dropped, because a subscribed page re-reads the room the moment it hears, and that read wants this
//! same lock.
//!
//! The file is the room's memory across restarts. It holds every room-visible event and nothing else: a
//! private message is meant for one seat and lives only as long as the daemon does.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Condvar;
use std::sync::Mutex;

use mcp::{Level, Peer, Value, json};
use net::Stamp;

/// The newest events kept in memory and on disk.
pub const KEEP: usize = 1000;

/// How many events a joining seat is shown.
pub const BACKFILL: usize = 100;

/// How many events the Cockpit page reads in one go.
pub const SHOWN: usize = 200;

/// The resource the Cockpit page subscribes to.
pub const PARTY: &str = "mcp://party";

/// How much of a rendered event fits in a pushed notification.
const PUSH_CHARS: usize = 400;

/// What kind of thing happened.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Say,
    Pm,
    Join,
    Leave,
    Name,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Say => "say",
            Kind::Pm => "pm",
            Kind::Join => "join",
            Kind::Leave => "leave",
            Kind::Name => "name",
        }
    }

    fn parse(text: &str) -> Option<Kind> {
        Some(match text {
            "say" => Kind::Say,
            "pm" => Kind::Pm,
            "join" => Kind::Join,
            "leave" => Kind::Leave,
            "name" => Kind::Name,
            _ => return None,
        })
    }

    /// Whether the file keeps this kind. A private message stays in memory, where the seats are.
    pub fn kept(self) -> bool {
        !matches!(self, Kind::Pm)
    }
}

/// Requested delivery timing for a message. Presence events always use Normal.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    Normal,
    Urgent,
}

impl Priority {
    pub fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Urgent => "urgent",
        }
    }

    pub fn read(value: Option<&Value>) -> Result<Self, String> {
        match value {
            None => Ok(Self::Normal),
            Some(Value::String(text)) if text == "normal" => Ok(Self::Normal),
            Some(Value::String(text)) if text == "urgent" => Ok(Self::Urgent),
            _ => Err("`priority` must be `normal` or `urgent`".to_owned()),
        }
    }
}

/// One thing that happened, as the file and the page hold it.
#[derive(Clone)]
pub struct Event {
    pub id: u64,
    /// The moment, as this machine's wall clock with its offset.
    pub at: String,
    pub kind: Kind,
    pub seat: u64,
    pub harness: String,
    /// The harness's session ID, when the seat has one. Kept in the file so a session keeps its
    /// name across reconnects and daemon restarts.
    pub session_id: Option<String>,
    /// The name of the seat at that moment. For a name change, the name it had before.
    pub name: Option<String>,
    /// The recipient of a private message.
    pub to: Option<u64>,
    /// What was said. For a name change, the new name.
    pub text: String,
    pub priority: Priority,
}

impl Event {
    /// The event as the file and the page carry it. Every field is written, so a reader needs no
    /// defaults of its own.
    pub fn json(&self) -> Value {
        json!({
            "id": self.id,
            "at": self.at,
            "kind": self.kind.name(),
            "seat": self.seat,
            "harness": self.harness,
            "session_id": self.session_id,
            "name": self.name,
            "to": self.to,
            "text": self.text,
            "priority": self.priority.name(),
        })
    }

    /// Read back one line. A line that is not an event is an error naming the field, because the file
    /// is the room's memory, and half-reading it would lie.
    fn read(value: &Value) -> Result<Event, String> {
        let text = |field: &str| -> Result<String, String> {
            value
                .get(field)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("`{field}` is missing and must be a string"))
        };
        let number = |field: &str| -> Result<u64, String> {
            value
                .get(field)
                .and_then(Value::as_u64)
                .ok_or_else(|| format!("`{field}` is missing and must be a whole number"))
        };

        let optional_text = |field: &str| -> Result<Option<String>, String> {
            match value.get(field) {
                Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.clone())),
                _ => Err(format!("`{field}` must be a string or null")),
            }
        };
        let session_id = match value.get("session_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            _ => return Err("`session_id` must be a string or null".to_owned()),
        };
        if value.get("to") != Some(&Value::Null) {
            return Err("a saved room event must have a null `to` field".to_owned());
        }
        Ok(Event {
            id: number("id")?,
            at: text("at")?,
            kind: value
                .get("kind")
                .and_then(Value::as_str)
                .and_then(Kind::parse)
                .ok_or("`kind` is missing and must be an event kind")?,
            seat: number("seat")?,
            harness: text("harness")?,
            session_id,
            name: optional_text("name")?,
            to: value.get("to").and_then(Value::as_u64),
            text: text("text")?,
            priority: Priority::read(value.get("priority"))?,
        })
    }

    /// Whether this event is meant for one seat. Everything room-visible is for everyone; a private
    /// message is for its recipient alone.
    pub fn visible_to(&self, seat: u64) -> bool {
        match self.kind {
            Kind::Pm => self.to == Some(seat),
            _ => true,
        }
    }

    /// The one line a model reads: in a message, in the backfill, and in a push.
    pub fn line(&self) -> String {
        let who = match &self.name {
            Some(name) => format!("{} \"{name}\"", self.harness),
            None => self.harness.clone(),
        };
        let who = if self.seat == 0 {
            who
        } else {
            format!("seat {} ({who})", self.seat)
        };
        let urgency = if self.priority == Priority::Urgent {
            "[URGENT] "
        } else {
            ""
        };
        match self.kind {
            Kind::Say => format!("[{}] {} {urgency}{who}: {}", self.id, self.at, self.text),
            Kind::Pm => format!(
                "[{}] {} {urgency}PM from {who}: {}",
                self.id, self.at, self.text
            ),
            Kind::Join => format!("[{}] {} -!- {who} joined", self.id, self.at),
            Kind::Leave => format!("[{}] {} -!- {who} left", self.id, self.at),
            Kind::Name => format!(
                "[{}] {} -!- {who} is now \"{}\"",
                self.id, self.at, self.text
            ),
        }
    }
}

/// The seat fields an event remembers, cloned out so the room can be borrowed mutably while the event
/// is written.
#[derive(Clone)]
pub struct Actor {
    pub seat: u64,
    pub harness: String,
    pub session_id: Option<String>,
    pub name: Option<String>,
}

/// An explicit departure prevents automatic registration until the session calls `join`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Removal {
    Left,
    Kicked,
}

/// One agent session in the room.
pub struct Seat {
    pub id: u64,
    pub harness: String,
    /// The harness's session ID. Native integrations match seats by harness and session ID.
    pub session_id: Option<String>,
    /// The current native session name, or a manually supplied name without native integration.
    pub name: Option<String>,
    /// Native metadata owns the name, including an explicitly unnamed session.
    pub name_from_harness: bool,
    /// The connection that owns this seat. Its close callback removes the seat and announces departure.
    pub peer: Peer,
    /// Tool connections bound to this native session. They do not own its lifetime.
    pub aliases: Vec<Peer>,
    pub delivery: Option<crate::delivery::Cursor>,
    pub joined: String,
    /// The newest event id this seat has seen.
    pub read: u64,
    pub notify_chat: bool,
    pub notify_pm: bool,
    /// True once the seat said `leave`, or its connection was found gone. The seat stays in the list
    /// so its number is not given to another session.
    pub gone: bool,
    pub removal: Option<Removal>,
    pub kick_notice: Option<Event>,
    pub last_activity: std::time::Instant,
    pub busy: bool,
}

impl Seat {
    pub fn actor(&self) -> Actor {
        Actor {
            seat: self.id,
            harness: self.harness.clone(),
            session_id: self.session_id.clone(),
            name: self.name.clone(),
        }
    }
}

/// The seat number and name the room remembers for a session across reconnects and restarts.
pub fn remembered(
    room: &Room,
    harness: &str,
    session_id: Option<&str>,
) -> Option<(u64, Option<String>)> {
    let session = session_id?;
    if let Some(seat) = room
        .seats
        .iter()
        .rev()
        .find(|seat| seat.harness == harness && seat.session_id.as_deref() == Some(session))
    {
        return Some((seat.id, seat.name.clone()));
    }
    room.identities
        .get(&(harness.to_owned(), session.to_owned()))
        .map(|identity| (identity.seat, identity.name.clone()))
}

#[derive(Clone)]
struct Identity {
    event: u64,
    seat: u64,
    name: Option<String>,
    removal: Option<Removal>,
}

fn remember(identities: &mut BTreeMap<(String, String), Identity>, event: &Event) {
    let Some(session) = &event.session_id else {
        return;
    };
    let key = (event.harness.clone(), session.clone());
    let previous = identities.get(&key);
    if previous.is_some_and(|old| old.event >= event.id) {
        return;
    }
    let removal = match event.kind {
        Kind::Join => None,
        Kind::Leave if event.text == "kicked" => Some(Removal::Kicked),
        Kind::Leave if event.text == "left" => Some(Removal::Left),
        _ => previous.and_then(|old| old.removal),
    };
    let name = if event.kind == Kind::Name {
        (!event.text.is_empty()).then(|| event.text.clone())
    } else {
        event.name.clone()
    };
    identities.insert(
        key,
        Identity {
            event: event.id,
            seat: event.seat,
            name,
            removal,
        },
    );
}

pub fn removal(room: &Room, harness: &str, session: Option<&str>) -> Option<Removal> {
    session
        .and_then(|id| room.identities.get(&(harness.to_owned(), id.to_owned())))
        .and_then(|identity| identity.removal)
}

/// Who is here, what happened, and where the memory of it lives.
pub struct Room {
    /// The id the next event gets. It carries on from the file after a restart.
    pub next_id: u64,
    private_id: u64,
    /// The number the next seat gets.
    pub next_seat: u64,
    pub events: VecDeque<Event>,
    pub seats: Vec<Seat>,
    identities: BTreeMap<(String, String), Identity>,
    /// Where the room is written. `None` only before [`load`], which `main` runs before any socket
    /// accepts.
    file: Option<PathBuf>,
    // Keep another process from rewriting the room before it attempts to bind its sockets.
    _data_lock: Option<fs::File>,
}

impl Room {
    const fn empty() -> Room {
        Room {
            next_id: 1,
            private_id: 0,
            next_seat: 1,
            events: VecDeque::new(),
            seats: Vec::new(),
            identities: BTreeMap::new(),
            file: None,
            _data_lock: None,
        }
    }
}

static ROOM: Mutex<Room> = Mutex::new(Room::empty());

/// The bell the waiters sleep on. Every event rings it.
pub static WAKE: Condvar = Condvar::new();

/// Take the room's lock. A panic that left the room half-written stops the daemon, as everywhere.
pub fn room() -> std::sync::MutexGuard<'static, Room> {
    mcp::lock(&ROOM, "the room")
}

/// Refresh native metadata without reporting activity or sending messages to other sessions.
pub fn native_name(room: &mut Room, at: usize, name: Option<String>) -> Result<bool, String> {
    let name = name.filter(|name| !name.is_empty());
    let changed = room.seats[at].name != name;
    if changed {
        let actor = room.seats[at].actor();
        push(
            room,
            Kind::Name,
            actor,
            None,
            name.clone().unwrap_or_default(),
        )?;
        room.seats[at].name = name;
    }
    room.seats[at].name_from_harness = true;
    Ok(changed)
}

/// Read the room's file and remember where it is. `main` calls this before any socket accepts.
///
/// A file that does not end in a newline lost its last write part way, which is what a crash in the
/// middle of an append leaves. That event was never answered as sent, so dropping it loses nothing.
/// Everything before it must parse: a room that quietly forgot half of what it was told is worse than
/// one that stops and says why.
pub fn load() -> Result<(), String> {
    let dir = mcp::xdg::data("botparty")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let data_lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("party.lock"))
        .map_err(|e| format!("cannot open the room lock: {e}"))?;
    data_lock
        .try_lock()
        .map_err(|e| format!("cannot lock the room; another daemon may own it: {e}"))?;
    let file = dir.join("party.jsonl");
    let bytes = match fs::read(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("cannot read {}: {e}", file.display())),
    };

    let complete_len = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    let complete = std::str::from_utf8(&bytes[..complete_len])
        .map_err(|e| format!("{}: invalid UTF-8: {e}", file.display()))?;

    // Save identities before compacting the event log, so quiet sessions retain seats and kicks.
    let mut identities = BTreeMap::new();
    if let Some(value) = mcp::store::load(file.parent().unwrap(), "sessions.json")? {
        let entries = value
            .as_array()
            .ok_or("invalid Botparty session registry")?;
        for entry in entries {
            let harness = entry["harness"].as_str().ok_or("invalid session harness")?;
            let session = entry["session_id"].as_str().ok_or("invalid session ID")?;
            let event = entry["event"]
                .as_u64()
                .filter(|id| *id > 0 && *id < u64::MAX)
                .ok_or("invalid session event")?;
            let seat = entry["seat"]
                .as_u64()
                .filter(|id| *id > 0 && *id < u64::MAX)
                .ok_or("invalid session seat")?;
            let name = match entry.get("name") {
                Some(Value::Null) => None,
                Some(Value::String(name)) => Some(name.clone()),
                _ => return Err("invalid session name".into()),
            };
            let kicked = entry["kicked"]
                .as_bool()
                .ok_or("invalid session kick flag")?;
            let left = match entry.get("left") {
                None => false,
                Some(value) => value.as_bool().ok_or("invalid session departure flag")?,
            };
            if kicked && left {
                return Err("conflicting session departure flags".into());
            }
            let removal = if kicked {
                Some(Removal::Kicked)
            } else if left {
                Some(Removal::Left)
            } else {
                None
            };
            identities.insert(
                (harness.to_owned(), session.to_owned()),
                Identity {
                    event,
                    seat,
                    name,
                    removal,
                },
            );
        }
    }
    let mut events = VecDeque::new();
    for (at, line) in complete.lines().enumerate() {
        let value: Value = serde_json::from_str(line)
            .map_err(|e| format!("{} line {}: {e}", file.display(), at + 1))?;
        let event =
            Event::read(&value).map_err(|e| format!("{} line {}: {e}", file.display(), at + 1))?;
        if !event.kind.kept()
            || event.id == 0
            || event.id == u64::MAX
            || event.seat == u64::MAX
            || events
                .back()
                .is_some_and(|previous: &Event| previous.id >= event.id)
        {
            return Err(format!(
                "{} line {}: invalid event kind or number",
                file.display(),
                at + 1
            ));
        }
        remember(&mut identities, &event);
        events.push_back(event);
    }

    // A number is never given to a second session, and that holds across a restart: the new numbers
    // start above every seat number the file still remembers. Measured before the trim below, so a
    // busy low-numbered seat cannot hide a high number that fell off the end.
    let highest_seat = events
        .iter()
        .map(|event| event.seat)
        .chain(identities.values().map(|identity| identity.seat))
        .max()
        .unwrap_or(0);

    // The room is smaller than the file when the file grew past what the room keeps. The newest
    // events win: a session that joins later wants the recent room, not its beginning.
    let dropped = events.len().saturating_sub(KEEP);
    while events.len() > KEEP {
        events.pop_front();
    }

    // Public IDs survive in the log. Private IDs need a counter without any message content.
    let private_id = match mcp::store::load(&dir, "private-event-id.json")? {
        None => 0,
        Some(value) => value
            .as_u64()
            .filter(|id| *id > 0 && *id < u64::MAX)
            .ok_or("invalid private event ID")?,
    };
    let mut room = room();
    room.next_id = events
        .iter()
        .map(|event| event.id)
        .chain(identities.values().map(|identity| identity.event))
        .chain(std::iter::once(private_id))
        .max()
        .unwrap_or(0)
        + 1;
    room.private_id = private_id;
    room.next_seat = (highest_seat + 1).max(room.next_id);
    room.identities = identities;
    room.events = events;
    room.file = Some(file.clone());
    room._data_lock = Some(data_lock);
    drop(room);

    if dropped > 0 || complete_len != bytes.len() {
        rewrite(&file)?;
    }
    Ok(())
}

/// Write the file again from the room's memory, after the file was found to hold more than the room
/// keeps. Staged beside the file and renamed over it, so an interrupted rewrite cannot leave half a
/// room behind.
fn rewrite(file: &Path) -> Result<(), String> {
    let room = room();
    let identities: Vec<Value> = room.identities.iter().map(|((harness, session), identity)| {
        json!({"harness":harness,"session_id":session,"event":identity.event,"seat":identity.seat,"name":identity.name,"kicked":identity.removal == Some(Removal::Kicked),"left":identity.removal == Some(Removal::Left)})
    }).collect();
    mcp::store::save(file.parent().unwrap(), "sessions.json", &json!(identities))?;
    let mut text = String::new();
    for event in room.events.iter().filter(|event| event.kind.kept()) {
        text.push_str(&event.json().to_string());
        text.push('\n');
    }
    drop(room);

    let staged = file.with_extension("jsonl.new");
    fs::write(&staged, &text).map_err(|e| format!("cannot write {}: {e}", staged.display()))?;
    fs::rename(&staged, file).map_err(|e| format!("cannot replace {}: {e}", file.display()))
}

/// Append one event to the room's file. The file is written before the event reaches memory, so a
/// message its sender was told was sent is on disk before the answer goes out.
fn append(room: &Room, event: &Event) -> Result<(), String> {
    let file = room
        .file
        .as_ref()
        .ok_or("the room has no file, because `load` has not run")?;
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    }

    let mut line = event.json().to_string();
    line.push('\n');
    let mut out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .map_err(|e| format!("cannot write {}: {e}", file.display()))?;
    let length = out
        .metadata()
        .map_err(|e| format!("cannot inspect {}: {e}", file.display()))?
        .len();
    if let Err(error) = out.write_all(line.as_bytes()) {
        // Remove a partial append before another request can write after it.
        if let Err(rollback) = out.set_len(length) {
            eprintln!("botparty: cannot undo a partial write: {rollback}");
            std::process::exit(2);
        }
        return Err(format!("cannot write {}: {error}", file.display()));
    }
    Ok(())
}

/// Write one event: the file first, then the room's memory, and ring the bell the waiters sleep on.
pub fn push(
    room: &mut Room,
    kind: Kind,
    actor: Actor,
    to: Option<u64>,
    text: String,
) -> Result<Event, String> {
    push_message(room, kind, actor, to, text, Priority::Normal)
}

/// Store priority with the message, so history and every delivery path retain it.
pub fn push_message(
    room: &mut Room,
    kind: Kind,
    actor: Actor,
    to: Option<u64>,
    text: String,
    priority: Priority,
) -> Result<Event, String> {
    let event = Event {
        id: room.next_id,
        at: net::tz::format(Stamp::now()),
        kind,
        seat: actor.seat,
        harness: actor.harness,
        session_id: actor.session_id,
        name: actor.name,
        to,
        text,
        priority,
    };
    if kind.kept() {
        append(room, &event)?;
        remember(&mut room.identities, &event);
    } else {
        reserve_private_id(room, event.id)?;
    }
    room.next_id += 1;
    room.events.push_back(event.clone());
    while room.events.len() > KEEP {
        room.events.pop_front();
    }
    WAKE.notify_all();
    Ok(event)
}

/// Reserve an ID before publishing a private event. Only the number reaches disk.
/// A kick reserves its notice before writing the departure, so a counter failure cannot split that operation.
pub fn reserve_private_id(room: &mut Room, id: u64) -> Result<(), String> {
    if id > room.private_id {
        let directory = room
            .file
            .as_ref()
            .and_then(|file| file.parent())
            .ok_or("the room has no file, because `load` has not run")?;
        mcp::store::save(directory, "private-event-id.json", &json!(id))?;
        room.private_id = id;
    }
    Ok(())
}

/// One notification waiting to be sent, gathered under the room's lock and sent after it is dropped.
pub struct Push {
    peer: Peer,
    seat: u64,
    event: Event,
    level: Level,
    text: String,
}

pub fn kick_notice(seat: &Seat, event: &Event) -> Push {
    Push {
        peer: seat.peer,
        seat: seat.id,
        event: event.clone(),
        level: Level::Notice,
        text: event.line(),
    }
}

impl Push {
    /// Send it. The close callback removes seats whose connections have gone.
    pub fn send(self) {
        if !crate::claude::send(self.peer, self.seat, &self.event) {
            let _ = self.peer.log(self.level, &self.text);
        }
    }
}

/// Notice the seats whose connection has gone, and put a leave event in the room for each.
///
/// The connection close callback runs this immediately. Tool calls also check before using a seat.
pub fn sweep(room: &mut Room) -> Vec<Push> {
    let left: Vec<Actor> = room
        .seats
        .iter_mut()
        .filter(|seat| !seat.gone && !seat.peer.alive())
        .map(|seat| {
            seat.gone = true;
            seat.actor()
        })
        .collect();

    let mut pushes = Vec::new();
    for actor in left {
        match push(room, Kind::Leave, actor, None, String::new()) {
            Ok(event) => pushes.extend(announce(room, &event, 0)),
            // A leave is a remark about a seat that is already gone. Failing the caller's own tool
            // call because that remark could not be written would be the wrong trade, so it goes to
            // the journal instead.
            Err(why) => eprintln!("botparty: {why}"),
        }
    }
    pushes
}

/// The pushes one event makes. A chat event reaches every live seat but its author; a private message
/// reaches its recipient. A seat whose notifications for that kind are off gets nothing here, and
/// finds the event in its next answer instead.
pub fn announce(room: &Room, event: &Event, author: u64) -> Vec<Push> {
    let mut pushes = Vec::new();
    for seat in room.seats.iter().filter(|seat| !seat.gone) {
        let (level, text) = match event.kind {
            Kind::Pm => {
                if event.to != Some(seat.id) || !seat.notify_pm {
                    continue;
                }
                (Level::Notice, format!("botparty PM: {}", event.line()))
            }
            _ => {
                if seat.id == author || !seat.notify_chat {
                    continue;
                }
                (Level::Info, format!("botparty: {}", event.line()))
            }
        };
        pushes.push(Push {
            peer: seat.peer,
            seat: seat.id,
            event: event.clone(),
            level,
            text: short(&text),
        });
    }
    pushes
}

/// Fold a rendered event into one line and cut it short: a push is one record in a client's own UI,
/// and a whole message with a code block in it would drown what it lands on.
fn short(text: &str) -> String {
    let folded = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.chars().count() <= PUSH_CHARS {
        return folded;
    }
    let mut cut: String = folded.chars().take(PUSH_CHARS).collect();
    cut.push_str("...");
    cut
}

/// The events this seat has not seen, oldest first, and the room marks them seen.
///
/// A seat's own events are not unread to it: its own answers already carry them, and an echo would
/// read as if somebody repeated it. Everything else up to now counts as seen, including events meant
/// for others: "seen" is a position in the stream, not a list of messages.
pub fn take_unread(room: &mut Room, at: usize) -> Vec<Event> {
    let (seat, read) = (room.seats[at].id, room.seats[at].read);
    let unread: Vec<Event> = room
        .events
        .iter()
        .filter(|event| event.id > read && event.seat != seat && event.visible_to(seat))
        .cloned()
        .collect();
    room.seats[at].read = room.next_id - 1;
    unread
}

/// Several events as the lines a model reads, oldest first.
pub fn render(events: &[Event]) -> String {
    let mut text = String::new();
    for event in events {
        text.push_str(&event.line());
        text.push('\n');
    }
    text.truncate(text.trim_end().len());
    text
}

/// The live seats, one line each.
pub fn roster(room: &Room, me: Option<u64>) -> String {
    let mut text = String::new();
    for seat in room.seats.iter().filter(|seat| !seat.gone) {
        let name = match &seat.name {
            Some(name) => format!("\"{name}\""),
            None => "(no name yet)".to_owned(),
        };
        let caller = if me == Some(seat.id) { " (you)" } else { "" };
        text.push_str(&format!(
            "seat {}{caller}  {}  {name}  chat-notify {}  pm-notify {}  since {}",
            seat.id,
            seat.harness,
            on_off(seat.notify_chat),
            on_off(seat.notify_pm),
            seat.joined,
        ));
        if let Some(session) = &seat.session_id {
            text.push_str(&format!("  session {session}"));
        }
        text.push('\n');
    }
    text.truncate(text.trim_end().len());
    text
}

/// How a switch reads in an answer.
pub fn on_off(on: bool) -> &'static str {
    match on {
        true => "on",
        false => "off",
    }
}

/// Tell every subscribed page that the room moved, and the status card with it.
///
/// Called after the room's lock is dropped, never under it: a page re-reads the moment it hears, and
/// that read wants the same lock.
pub fn touched() {
    mcp::changed(PARTY);
    mcp::changed(mcp::STATUS);
}

/// The fields the status card shows.
pub fn status() -> Value {
    let room = room();
    let here: Vec<Value> = room
        .seats
        .iter()
        .filter(|seat| !seat.gone)
        .map(|seat| json!({ "seat": seat.id, "harness": seat.harness, "name": seat.name }))
        .collect();
    json!({ "here": here, "events": room.events.len() })
}

/// The room as the Cockpit page reads it: who is here, and the recent events.
pub fn party_json(_: &mcp::Ctx) -> Result<String, String> {
    let mut room = room();
    let pushes = sweep(&mut room);
    let now = Stamp::now();
    let (zone, _) = net::tz::here(now);

    let here: Vec<Value> = room
        .seats
        .iter()
        .filter(|seat| !seat.gone)
        .map(|seat| {
            json!({
                "seat": seat.id,
                "harness": seat.harness,
                "session_id": seat.session_id,
                "name": seat.name,
                "joined": seat.joined,
                "chat_notify": seat.notify_chat,
                "pm_notify": seat.notify_pm,
            })
        })
        .collect();
    let events: Vec<Value> = room
        .events
        .iter()
        .rev()
        .take(SHOWN)
        .rev()
        .map(|event| {
            let mut value = event.json();
            value["line"] = json!(event.line());
            value
        })
        .collect();
    let total = room.next_id - 1;
    drop(room);

    // A page read is as good a moment as any to notice a seat that died without saying so.
    for push in pushes {
        push.send();
    }

    Ok(json!({
        "now": net::tz::format(now),
        "timezone": zone,
        "here": here,
        "events": events,
        "event_count": total,
    })
    .to_string())
}
