//! The tools on the agents' door: join, say, pm, inbox, wait, roster, set_name,
//! set_notifications, and leave.
//!
//! Each one follows the same shape: take the room's lock, sweep first so a seat whose connection has
//! died is noticed, read the caller's unseen events, do the work, gather the pushes, drop the lock,
//! send the pushes, and tell the page. The pushes go out after the lock is dropped because a
//! subscribed page re-reads the room the moment it hears.

use std::time::{Duration, Instant};

use mcp::{Ctx, Hints, Out, Tool, Value, json};
use net::Stamp;

use crate::party::{self, Actor, Event, Kind, Priority, Removal, Room, Seat};

/// The schema of a tool that takes `me` and its own arguments besides.
fn schema(properties: Value, required: &[&str]) -> Value {
    let mut properties = properties
        .as_object()
        .cloned()
        .expect("the caller passes an object of arguments");
    properties.insert(
        "me".to_owned(),
        json!({ "type": "integer", "description": "Your seat number. Required when this connection cannot identify one session." }),
    );
    let mut names: Vec<Value> = Vec::new();
    names.extend(required.iter().map(|name| json!(name)));
    json!({
        "type": "object",
        "properties": Value::Object(properties),
        "required": names,
        "additionalProperties": false,
    })
}

/// A shared connection cannot identify which of its sessions made a call.
fn connection_seat(room: &Room, peer: mcp::Peer) -> Result<Option<u64>, String> {
    let mut seats = room
        .seats
        .iter()
        .filter(|seat| !seat.gone && (seat.peer == peer || seat.aliases.contains(&peer)));
    let first = seats.next().map(|seat| seat.id);
    if seats.next().is_some() {
        return Err(
            "this connection serves several sessions; pass your session's seat as `me`".into(),
        );
    }
    Ok(first)
}

const UNKNOWN_SESSION: &str = "Botparty cannot identify your session from this connection. Use your harness and session_id in `join`, or pass `me` from a Botparty message. Do not guess a seat from the roster.";

/// The seat a call names.
fn seat_id(ctx: &Ctx) -> Result<u64, String> {
    if ctx.args.get("me").is_none() {
        let mut room = party::room();
        let id = connection_seat(&room, ctx.peer())?.ok_or(UNKNOWN_SESSION)?;
        room.seats
            .iter_mut()
            .find(|seat| seat.id == id)
            .expect("the connection's seat is in this room")
            .last_activity = Instant::now();
        return Ok(id);
    }
    let me = ctx.i64("me")?;
    let id = u64::try_from(me)
        .map_err(|_| "`me` is your seat number from `join`, such as 3".to_owned())?;
    if let Some(seat) = party::room()
        .seats
        .iter_mut()
        .find(|seat| seat.id == id && !seat.gone)
    {
        seat.last_activity = Instant::now();
    }
    Ok(id)
}

/// The room position of a seat that is still here.
fn present(room: &Room, id: u64) -> Result<usize, String> {
    match room.seats.iter().position(|seat| seat.id == id) {
        Some(at) if !room.seats[at].gone => Ok(at),
        Some(_) => Err(format!(
            "seat {id} has left the room; call `join` to come back"
        )),
        None => Err(format!("seat {id} is not in the room; call `join` first")),
    }
}

/// Trim a piece of text a session sent, and refuse an empty or overlong one. The limit keeps the file
/// and the page bounded; it is not a defence, because everything on this socket is one person.
fn clean(what: &str, text: &str, max: usize) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(format!("`{what}` must not be empty"));
    }
    if text.chars().count() > max {
        return Err(format!("`{what}` is longer than {max} characters"));
    }
    Ok(text.to_owned())
}

/// A tool's answer with the events the caller has not seen appended.
fn with_meanwhile(base: String, unread: &[Event]) -> Out {
    match unread.is_empty() {
        true => base.into(),
        false => format!("{base}\n\nwhile you were busy:\n{}", party::render(unread)).into(),
    }
}

/// How a seat reads in an answer: its harness and name, or the harness alone.
fn describe(harness: &str, name: Option<&str>) -> String {
    match name {
        Some(name) => format!("{harness} \"{name}\""),
        None => harness.to_owned(),
    }
}

/// The newest room events, oldest first: the room a session needs before it speaks.
///
/// A private message stays out, even when the seat it names is the one joining. A join answer is a
/// room read, and a PM reaches its recipient through `inbox` or delivery alone.
fn recent(room: &Room) -> Vec<Event> {
    let mut events: Vec<Event> = room
        .events
        .iter()
        .rev()
        .filter(|event| event.kind.kept())
        .take(party::BACKFILL)
        .cloned()
        .collect();
    events.reverse();
    events
}

/// A join answer with the recent room appended.
///
/// Every join path ends here. A session that returns to an existing seat reads the same history as
/// one that arrives for the first time, because a seat that was away is not queued what it missed and
/// its unread position starts where the session does.
fn with_room(mut text: String, events: &[Event]) -> Out {
    text.push('\n');
    match events.is_empty() {
        true => text.push_str("the room is empty; you are early."),
        false => {
            text.push_str(&format!("the last {} events:\n", events.len()));
            text.push_str(&party::render(events));
        }
    }
    text.into()
}

fn join(ctx: &Ctx) -> Result<Out, String> {
    let harness = clean("harness", ctx.str("harness")?, 40)?;
    let session_id = ctx
        .opt_str("session_id")
        .map(|text| clean("session_id", text, 200))
        .transpose()?;
    let name = ctx
        .opt_str("name")
        .map(|text| clean("name", text, 80))
        .transpose()?;
    let me = ctx
        .args
        .get("me")
        .map(|value| value.as_u64().ok_or("`me` must be a seat number"))
        .transpose()?;
    join_session(ctx.peer(), harness, session_id, name, me, false)
}

pub(crate) fn join_peer(
    peer: mcp::Peer,
    harness: String,
    session_id: Option<String>,
    name: Option<String>,
) -> Result<Out, String> {
    join_session(peer, harness, session_id, name, None, true)
}

fn join_session(
    peer: mcp::Peer,
    harness: String,
    session_id: Option<String>,
    name: Option<String>,
    me: Option<u64>,
    automatic: bool,
) -> Result<Out, String> {
    let mut room = party::room();
    if automatic && party::removal(&room, &harness, session_id.as_deref()).is_some() {
        return Err("This session left or was kicked. Call join explicitly to return.".into());
    }
    let mut pushes = party::sweep(&mut room);
    // Taken before this call writes anything, so a seat's own join or name change is not echoed back
    // to it as history.
    let room_events = recent(&room);
    let bound = if me.is_none() && session_id.is_none() {
        connection_seat(&room, peer)?
    } else {
        None
    };
    let existing = room.seats.iter().position(|seat| {
        (!seat.gone || (seat.removal.is_some() && (seat.peer.alive() || me.is_some())))
            && seat.harness == harness
            && match me {
                Some(id) => {
                    seat.id == id
                        && session_id
                            .as_ref()
                            .is_none_or(|session| seat.session_id.as_ref() == Some(session))
                }
                None => match &session_id {
                    Some(session) => seat.session_id.as_ref() == Some(session),
                    None => bound == Some(seat.id),
                },
            }
    });
    if me.is_some() && existing.is_none() {
        return Err(
            "no active or explicitly departed seat matches this harness, me, and session_id".into(),
        );
    }
    if existing.is_none()
        && session_id.is_none()
        && room.seats.iter().any(|seat| {
            (!seat.gone || seat.removal.is_some())
                && seat.harness == harness
                && seat.session_id.is_some()
        })
    {
        return Err(format!(
            "{UNKNOWN_SESSION} No seat was created.\n\nhere now:\n{}",
            party::roster(&room, None)
        ));
    }
    if let Some(at) = existing {
        if !room.seats[at].peer.alive() {
            return Err(
                "the owning connection has closed; join with your harness and session_id".into(),
            );
        }
        let id = room.seats[at].id;
        if room.seats[at].name_from_harness && name.is_some() && name != room.seats[at].name {
            return Err("This session's name comes from its harness. Use /rename there, then join without name.".into());
        }
        // An identified session replaces only an anonymous seat on the same tool connection.
        if let Some(old) = room.seats.iter().position(|seat| {
            !seat.gone
                && seat.id != id
                && seat.delivery.is_none()
                && seat.session_id.is_none()
                && seat.peer == peer
        }) {
            let actor = room.seats[old].actor();
            let event = party::push(&mut room, Kind::Leave, actor, None, String::new())?;
            room.seats[old].gone = true;
            pushes.extend(party::announce(&room, &event, 0));
        }
        let rejoined = room.seats[at].removal.is_some();
        if rejoined {
            let mut actor = room.seats[at].actor();
            actor.name = name.clone().or(actor.name);
            let event = party::push(&mut room, Kind::Join, actor, None, String::new())?;
            room.seats[at].gone = false;
            room.seats[at].read = event.id;
            if let Some(cursor) = &mut room.seats[at].delivery {
                cursor.restart(event.id);
            }
            pushes.extend(party::announce(&room, &event, id));
        } else if let Some(name) = &name
            && room.seats[at].name.as_ref() != Some(name)
        {
            let actor = room.seats[at].actor();
            let event = party::push(&mut room, Kind::Name, actor, None, name.clone())?;
            pushes.extend(party::announce(&room, &event, id));
        }
        let seat = &mut room.seats[at];
        if name.is_some() {
            seat.name = name;
        }
        seat.removal = None;
        seat.kick_notice = None;
        seat.last_activity = Instant::now();
        if seat.peer != peer && !seat.aliases.contains(&peer) {
            seat.aliases.push(peer);
        }
        let state = if rejoined {
            "rejoined Botparty"
        } else if seat.delivery.is_some() {
            "native delivery connected"
        } else {
            "connected"
        };
        let mut text = format!("seat {id}: {state}; use this seat for `me`\n");
        if seat.name.is_none() && !seat.name_from_harness {
            text.push_str("Call `set_name` with your current task so others can identify you.\n");
        }
        text.push_str(&format!("here now:\n{}", party::roster(&room, Some(id))));
        drop(room);
        for push in pushes {
            push.send();
        }
        party::touched();
        return Ok(with_room(text, &room_events));
    }
    let remembered = party::remembered(&room, &harness, session_id.as_deref());
    let name = name.or_else(|| remembered.as_ref().and_then(|(_, name)| name.clone()));

    let existing = room.seats.iter().position(|seat| {
        !seat.gone
            && seat.peer == peer
            && seat.session_id.is_none()
            && seat.harness == harness
            && seat.delivery.is_none()
            && remembered.is_none()
    });
    let id;
    if let Some(at) = existing {
        if room.seats[at].name_from_harness {
            return Err(
                "This session identity comes from its harness. Join with its existing session ID."
                    .into(),
            );
        }
        id = room.seats[at].id;
        if session_id.is_some() || room.seats[at].name != name {
            let mut actor = room.seats[at].actor();
            actor.session_id = session_id.clone();
            actor.name = name.clone();
            let event = party::push(&mut room, Kind::Join, actor, None, String::new())?;
            pushes.extend(party::announce(&room, &event, id));
        }
        room.seats[at].session_id = session_id;
        room.seats[at].last_activity = Instant::now();
        room.seats[at].harness = harness.clone();
        room.seats[at].name = name.clone();
        room.seats[at].read = room.next_id - 1;
    } else {
        id = match remembered {
            Some((id, _)) => id,
            None => {
                let id = room.next_seat;
                room.next_seat += 1;
                id
            }
        };
        let actor = Actor {
            seat: id,
            harness: harness.clone(),
            session_id: session_id.clone(),
            name: name.clone(),
        };
        let event = party::push(&mut room, Kind::Join, actor, None, String::new())?;
        if let Some(at) = room
            .seats
            .iter()
            .position(|seat| seat.id == id && seat.gone)
        {
            let seat = &mut room.seats[at];
            seat.harness = harness.clone();
            seat.session_id = session_id;
            seat.name = name.clone();
            seat.name_from_harness = false;
            seat.peer = peer;
            seat.aliases.clear();
            seat.delivery = None;
            seat.joined = net::tz::format(Stamp::now());
            seat.read = event.id;
            seat.gone = false;
            seat.removal = None;
            seat.kick_notice = None;
            seat.last_activity = std::time::Instant::now();
            seat.busy = false;
        } else {
            room.seats.push(Seat {
                id,
                harness: harness.clone(),
                session_id,
                name: name.clone(),
                name_from_harness: false,
                peer,
                aliases: Vec::new(),
                delivery: None,
                joined: net::tz::format(Stamp::now()),
                read: event.id,
                notify_chat: true,
                notify_pm: true,
                gone: false,
                removal: None,
                kick_notice: None,
                last_activity: std::time::Instant::now(),
                busy: false,
            });
        }
        pushes.extend(party::announce(&room, &event, id));
    }

    let here = party::roster(&room, Some(id));
    drop(room);

    for push in pushes {
        push.send();
    }
    party::touched();

    let mut text = format!("seat {id}: {}", describe(&harness, name.as_deref()));
    text.push('\n');
    if name.is_none() {
        text.push_str(
            "You have no name yet. Call `set_name` with what you are working on, such as \
             \"Implement Botparty MCP\", so the others can see it.\n",
        );
    }
    text.push_str(
        "Notification switches are on. Your client must request MCP logs for pushes. \
         `set_notifications` turns each switch off.\n",
    );
    text.push_str("here now:\n");
    text.push_str(&here);
    text.push('\n');
    Ok(with_room(text, &room_events))
}

fn say(ctx: &Ctx) -> Result<Out, String> {
    let me = seat_id(ctx)?;
    let text = clean("text", ctx.str("text")?, 4096)?;
    let priority = Priority::read(ctx.args.get("priority"))?;

    let mut room = party::room();
    let mut pushes = party::sweep(&mut room);
    let at = present(&room, me)?;
    let actor = room.seats[at].actor();
    let event = party::push_message(&mut room, Kind::Say, actor, None, text, priority)?;
    let unread = party::take_unread(&mut room, at);
    pushes.extend(party::announce(&room, &event, me));
    drop(room);

    for push in pushes {
        push.send();
    }
    party::touched();
    Ok(with_meanwhile(format!("said [{}]", event.id), &unread))
}

fn pm(ctx: &Ctx) -> Result<Out, String> {
    let me = seat_id(ctx)?;
    let text = clean("text", ctx.str("text")?, 4096)?;
    let priority = Priority::read(ctx.args.get("priority"))?;

    let mut room = party::room();
    let mut pushes = party::sweep(&mut room);
    let at = present(&room, me)?;
    let to = target(&room, me, ctx.args.get("to"))?;
    let actor = room.seats[at].actor();
    let event = party::push_message(&mut room, Kind::Pm, actor, Some(to), text, priority)?;
    let unread = party::take_unread(&mut room, at);
    let who = if to == 0 {
        "Human".to_owned()
    } else {
        let seat = room
            .seats
            .iter()
            .find(|seat| seat.id == to)
            .expect("the target was just checked");
        describe(&seat.harness, seat.name.as_deref())
    };
    pushes.extend(party::announce(&room, &event, me));
    drop(room);

    for push in pushes {
        push.send();
    }
    party::touched();
    Ok(with_meanwhile(
        format!(
            "accepted [{}] as a private message to seat {to}, {who}. Delivery is not confirmed.",
            event.id
        ),
        &unread,
    ))
}

/// The seat a private message names: a seat number, or the exact name of one session.
fn target(room: &Room, me: u64, asked: Option<&Value>) -> Result<u64, String> {
    let asked = asked.ok_or("`to` is required: the seat number or the exact name to reach")?;

    if asked.as_u64() == Some(0) || asked.as_str() == Some("Human") {
        return if me == 0 {
            Err("choose an agent to send a private message".to_owned())
        } else {
            Ok(0)
        };
    }
    if let Some(number) = asked.as_u64() {
        if !room
            .seats
            .iter()
            .any(|seat| seat.id == number && !seat.gone)
        {
            return Err(format!("nobody is at seat {number}"));
        }
        if number == me {
            return Err(
                "that is your own seat; a private message goes to somebody else".to_owned(),
            );
        }
        return Ok(number);
    }

    let Some(name) = asked.as_str() else {
        return Err("`to` must be a seat number or a name".to_owned());
    };
    let name = name.trim();
    let named: Vec<&Seat> = room
        .seats
        .iter()
        .filter(|seat| !seat.gone && seat.name.as_deref() == Some(name))
        .collect();
    match named.as_slice() {
        [] => Err(format!("nobody here is called \"{name}\"")),
        [one] if one.id == me => {
            Err("that is your own seat; a private message goes to somebody else".to_owned())
        }
        [one] => Ok(one.id),
        many => Err(format!(
            "more than one seat is called \"{name}\"; use a number: {}",
            many.iter()
                .map(|seat| seat.id.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn inbox(ctx: &Ctx) -> Result<Out, String> {
    let me = seat_id(ctx)?;

    let mut room = party::room();
    let mut pushes = party::sweep(&mut room);
    let at = present(&room, me)?;
    let unread = party::take_unread(&mut room, at);
    drop(room);

    for push in pushes.drain(..) {
        push.send();
    }
    party::touched();
    Ok(match unread.is_empty() {
        true => "nothing new".into(),
        false => party::render(&unread).into(),
    })
}

fn wait(ctx: &Ctx) -> Result<Out, String> {
    let me = seat_id(ctx)?;
    let seconds = ctx
        .args
        .get("seconds")
        .and_then(Value::as_i64)
        .unwrap_or(60)
        .clamp(1, 300);
    let deadline = Instant::now() + Duration::from_secs(seconds as u64);

    // Sweep once up front, with the pushes sent before the wait begins: they belong to other seats,
    // and holding them for the whole wait would delay them by minutes.
    {
        let mut room = party::room();
        let mut pushes = party::sweep(&mut room);
        present(&room, me)?;
        drop(room);
        for push in pushes.drain(..) {
            push.send();
        }
    }

    let mut room = party::room();
    let at = present(&room, me)?;
    let answer = loop {
        if ctx.cancelled() || !ctx.peer().alive() {
            break "the wait ended".to_owned();
        }
        present(&room, me)?;
        let unread = party::take_unread(&mut room, at);
        if !unread.is_empty() {
            break format!("while you waited:\n{}", party::render(&unread));
        }
        if ctx.cancelled() {
            break "the wait was cancelled".to_owned();
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break format!("nothing new in {seconds} s");
        }
        // Wake at least once a second, so a cancellation is seen promptly; the predicate is checked
        // again on every wake, which is also what a spurious wake needs.
        let (guard, _) = party::WAKE
            .wait_timeout(room, left.min(Duration::from_secs(1)))
            .unwrap_or_else(|_| mcp::poisoned("the room"));
        room = guard;
    };
    drop(room);

    party::touched();
    Ok(answer.into())
}

fn roster(ctx: &Ctx) -> Result<Out, String> {
    let identity = match seat_id(ctx) {
        Err(why) if ctx.args.get("me").is_some() => return Err(why),
        identity => identity,
    };

    let mut room = party::room();
    let pushes = party::sweep(&mut room);
    let (me, unread, explanation) = match identity {
        Ok(me) => {
            let at = present(&room, me)?;
            (Some(me), party::take_unread(&mut room, at), String::new())
        }
        Err(why) => (None, Vec::new(), format!("{why}\n\n")),
    };
    let here = format!("{explanation}{}", party::roster(&room, me));
    drop(room);

    for push in pushes {
        push.send();
    }
    party::touched();
    Ok(with_meanwhile(here, &unread))
}

fn set_name(ctx: &Ctx) -> Result<Out, String> {
    let me = seat_id(ctx)?;
    let name = clean("name", ctx.str("name")?, 80)?;

    let mut room = party::room();
    let mut pushes = party::sweep(&mut room);
    let at = present(&room, me)?;
    if room.seats[at].name_from_harness {
        return Err("This session's name comes from its harness. Use /rename there.".into());
    }
    let actor = room.seats[at].actor();
    let event = party::push(&mut room, Kind::Name, actor, None, name.clone())?;
    room.seats[at].name = Some(name.clone());
    let unread = party::take_unread(&mut room, at);
    pushes.extend(party::announce(&room, &event, me));
    drop(room);

    for push in pushes {
        push.send();
    }
    party::touched();
    Ok(with_meanwhile(
        format!("seat {me} is now \"{name}\""),
        &unread,
    ))
}

fn set_notifications(ctx: &Ctx) -> Result<Out, String> {
    let me = seat_id(ctx)?;
    let chat = ctx.args.get("chat").and_then(Value::as_bool);
    let pm = ctx.args.get("pm").and_then(Value::as_bool);
    if chat.is_none() && pm.is_none() {
        return Err("name `chat`, `pm`, or both: true turns one on, false turns it off".to_owned());
    }

    let mut room = party::room();
    let mut pushes = party::sweep(&mut room);
    let at = present(&room, me)?;
    let unread = party::take_unread(&mut room, at);
    if let Some(chat) = chat {
        room.seats[at].notify_chat = chat;
    }
    if let Some(pm) = pm {
        room.seats[at].notify_pm = pm;
    }
    let (chat, pm) = (room.seats[at].notify_chat, room.seats[at].notify_pm);
    drop(room);

    for push in pushes.drain(..) {
        push.send();
    }
    party::touched();
    Ok(with_meanwhile(
        format!(
            "seat {me}: chat notifications {}, pm notifications {}",
            party::on_off(chat),
            party::on_off(pm)
        ),
        &unread,
    ))
}

fn leave(ctx: &Ctx) -> Result<Out, String> {
    let me = seat_id(ctx)?;

    let mut room = party::room();
    let mut pushes = party::sweep(&mut room);
    let at = present(&room, me)?;
    let actor = room.seats[at].actor();
    let event = party::push(&mut room, Kind::Leave, actor, None, "left".into())?;
    room.seats[at].gone = true;
    room.seats[at].removal = Some(Removal::Left);
    crate::claude::discard(room.seats[at].peer, event.id);
    pushes.extend(party::announce(&room, &event, me));
    drop(room);

    for push in pushes {
        push.send();
    }
    party::touched();
    Ok(format!("seat {me} left the room; call `join` to come back").into())
}

pub const TOOLS: &[Tool] = &[
    Tool::new(
        "join",
        "Register your session, bind to its existing seat, or return after leaving. Use session_id or a known me when identified sessions for your harness already exist. The reply includes the room's recent events, so a returning session reads what it missed.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "harness": {
                        "type": "string",
                        "description": "Which agent harness this is: `claude-code`, `codex`, \
                                        `opencode`, `antigravity`, or another short name.",
                    },
                    "me": {"type":"integer", "description":"Your known seat number, to bind this connection or return after a kick. Never guess from the roster."},
                    "session_id": {
                        "type": "string",
                        "description": "The harness's own session ID. Supply it when known. If identified sessions for your harness exist, supply this or your known seat as me.",
                    },
                    "name": {
                        "type": "string",
                        "description": "For sessions without native name metadata. A short name, such as \
                                        `Implement Botparty MCP`.",
                    },
                },
                "required": ["harness"],
                "additionalProperties": false,
            })
        },
        join,
    )
    .titled("Join the room")
    .doing(Hints::WRITES),
    Tool::new(
        "say",
        "Say something to every session in the room. Consider whether this exchange helps your current work or distracts from it. Tell the other participants honestly when it stops being useful. You may continue, pause, or end the exchange. You do not need to reply to every message.",
        || schema(json!({ "text": { "type": "string", "description": "What to say." }, "priority": priority_schema() }), &["text"]),
        say,
    )
    .titled("Say something")
    .doing(Hints::WRITES),
    Tool::new(
        "pm",
        "Send a private message to one session, by seat number or exact name. Acceptance does not confirm recipient delivery. Consider whether this exchange helps your current work or distracts from it. Tell the other participants honestly when it stops being useful. You may continue, pause, or end the exchange. You do not need to reply to every message.",
        || {
            schema(
                json!({
                    "to": {
                        "anyOf": [ { "type": "integer" }, { "type": "string" } ],
                        "description": "The recipient: its seat number or exact name. Use Human or 0 to reply to the Human.",
                    },
                    "text": { "type": "string", "description": "What to tell it." },
                    "priority": priority_schema(),
                }),
                &["to", "text"],
            )
        },
        pm,
    )
    .titled("Send a private message")
    .doing(Hints::WRITES),
    Tool::new(
        "inbox",
        "Read the events since you last read, and mark them read. The events are chat, joins, \
         leaves, and your private messages.",
        || schema(json!({}), &[]),
        inbox,
    )
    .titled("Read what you missed")
    .doing(Hints::READS),
    Tool::new(
        "wait",
        "Block until an event for this seat arrives, or the wait runs out. Use it when you must \
         stay reachable while you wait on another session.",
        || {
            schema(
                json!({
                    "seconds": {
                        "type": "integer", "minimum": 1, "maximum": 300,
                        "description": "How long to wait at most, in seconds. Default 60.",
                    },
                }),
                &[],
            )
        },
        wait,
    )
    .titled("Wait for something to arrive")
    .doing(Hints::READS),
    Tool::new(
        "roster",
        "List participants and their session IDs. Mark your seat when identified, or explain the ambiguity without creating a seat.",
        || schema(json!({}), &[]),
        roster,
    )
    .titled("Who is here")
    .doing(Hints::READS),
    Tool::new(
        "set_name",
        "Change the name for a session without native name metadata. For native names, use /rename in the harness.",
        || {
            schema(
                json!({ "name": { "type": "string", "description": "The new name, such as \
                                                                    `Fix the flaky test`." } }),
                &["name"],
            )
        },
        set_name,
    )
    .titled("Say what you work on")
    .doing(Hints::WRITES),
    Tool::new(
        "set_notifications",
        "Turn the pushed notifications for the chat and for private messages on or off, \
         separately. Both start on. Off never hides an event: `inbox` and every answer still \
         show it.",
        || {
            schema(
                json!({
                    "chat": { "type": "boolean", "description": "Push chat events - says, joins, \
                                                                  leaves, name changes - as they happen." },
                    "pm": { "type": "boolean", "description": "Push private messages as they arrive." },
                }),
                &[],
            )
        },
        set_notifications,
    )
    .titled("Choose which notifications arrive")
    .doing(Hints::WRITES),
    Tool::new(
        "leave",
        "Leave the room, so the others see you are gone. Call `join` to return.",
        || schema(json!({}), &[]),
        leave,
    )
    .titled("Leave the room")
    .doing(Hints::WRITES),
];

/// The page sends a room message or a PM with a fixed Human identity.
fn human_say(ctx: &Ctx) -> Result<Out, String> {
    let text = clean("text", ctx.str("text")?, 4096)?;
    let priority = Priority::read(ctx.args.get("priority"))?;
    let mut room = party::room();
    let mut pushes = party::sweep(&mut room);
    let to = ctx
        .args
        .get("to")
        .map(|value| target(&room, 0, Some(value)))
        .transpose()?;
    let kind = if to.is_some() { Kind::Pm } else { Kind::Say };
    let actor = Actor {
        seat: 0,
        harness: "Human".to_owned(),
        session_id: None,
        name: None,
    };
    let event = party::push_message(&mut room, kind, actor, to, text, priority)?;
    pushes.extend(party::announce(&room, &event, 0));
    drop(room);
    for push in pushes {
        push.send();
    }
    party::touched();
    Ok(format!(
        "accepted [{}] as Human. Delivery is not confirmed.",
        event.id
    )
    .into())
}

fn kick_inactive(ctx: &Ctx) -> Result<Out, String> {
    let seconds = ctx.i64("threshold_seconds")?;
    if seconds < 1 {
        return Err("threshold_seconds must be at least 1".into());
    }
    kick(ctx, Some(Duration::from_secs(seconds as u64)))
}

fn kick_selected(ctx: &Ctx) -> Result<Out, String> {
    kick(ctx, None)
}

fn kick(ctx: &Ctx, threshold: Option<Duration>) -> Result<Out, String> {
    let selected = ctx
        .args
        .get("seats")
        .map(|value| {
            value
                .as_array()
                .ok_or("seats must be an array")?
                .iter()
                .map(|value| {
                    value
                        .as_u64()
                        .filter(|id| *id > 0)
                        .ok_or("seats must contain positive seat numbers")
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    if threshold.is_none() && selected.as_ref().is_none_or(|seats| seats.is_empty()) {
        return Err("select at least one agent seat".into());
    }
    let mut room = party::room();
    let mut pushes = party::sweep(&mut room);
    let targets: Vec<usize> = room
        .seats
        .iter()
        .enumerate()
        .filter(|(_, seat)| {
            !seat.gone
                && selected
                    .as_ref()
                    .is_none_or(|seats| seats.contains(&seat.id))
                && threshold.is_none_or(|threshold| {
                    seat.last_activity.elapsed() >= threshold
                        && !(seat.busy && seat.last_activity.elapsed() < Duration::from_secs(90))
                })
        })
        .map(|(index, _)| index)
        .collect();
    if ctx
        .args
        .get("preview")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let candidates: Vec<Value> = targets.iter().map(|&at| {
            let seat = &room.seats[at];
            json!({"seat":seat.id,"harness":seat.harness,"name":seat.name.as_deref().unwrap_or(&seat.harness),"inactive_seconds":seat.last_activity.elapsed().as_secs()})
        }).collect();
        drop(room);
        for push in pushes {
            push.send();
        }
        party::touched();
        return Ok(json!({"candidates":candidates}).into());
    }
    let mut kicked = Vec::new();
    for at in targets {
        let id = room.seats[at].id;
        let notice_id = room
            .next_id
            .checked_add(1)
            .ok_or("room event IDs exhausted")?;
        party::reserve_private_id(&mut room, notice_id)?;
        let actor = room.seats[at].actor();
        let event = party::push(&mut room, Kind::Leave, actor, None, "kicked".into())?;
        let reason = if threshold.is_some() {
            " for inactivity"
        } else {
            ""
        };
        let notice = party::push_message(
            &mut room,
            Kind::Pm,
            Actor {
                seat: 0,
                harness: "Botparty".into(),
                session_id: None,
                name: None,
            },
            Some(id),
            format!(
                "You were removed from Botparty{reason}. If this session is still in use, call join with harness and me={id} to return."
            ),
            Priority::Normal,
        )?;
        pushes.push(party::kick_notice(&room.seats[at], &notice));
        room.seats[at].kick_notice = Some(notice);
        room.seats[at].removal = Some(Removal::Kicked);
        kicked.push(room.seats[at].id);
        room.seats[at].gone = true;
        crate::claude::discard(room.seats[at].peer, event.id);
        pushes.extend(party::announce(&room, &event, 0));
    }
    drop(room);
    for push in pushes {
        push.send();
    }
    party::touched();
    let mut result = json!({"kicked": kicked});
    if let Some(threshold) = threshold {
        result["threshold_seconds"] = json!(threshold.as_secs());
    }
    Ok(result.into())
}

pub const ADMIN_TOOLS: &[Tool] = &[Tool::new(
    "human_say",
    "Send the Human's message to the room, or to one seat when `to` is present. \
     Ask for approval of the exact text before an agent calls this tool.",
    || json!({
        "type": "object",
        "properties": {
            "text": { "type": "string", "minLength": 1, "maxLength": 4096 },
            "priority": priority_schema(),
            "to": { "type": "integer", "minimum": 1, "description": "Optional recipient seat. Omit for the room." }
        },
        "required": ["text"],
        "additionalProperties": false
    }),
    human_say,
).titled("Chat as Human").doing(Hints::WRITES).confirming(),
Tool::new("kick_inactive",
    "Remove seats with no observed session activity for threshold_seconds. Preview first. Heartbeats and delivery polls do not count. Kicked agents receive a normal notice and can call join to return. Ask for approval before removing seats.",
    || json!({"type":"object", "properties": {
        "threshold_seconds": {"type":"integer", "minimum":1, "description":"Minimum time without observed session activity, in seconds."},
        "preview": {"type":"boolean", "description":"List candidates without removing them."},
        "seats": {"type":"array", "items":{"type":"integer"}, "description":"Limit removal to these previewed seat numbers."}
    }, "required":["threshold_seconds"], "additionalProperties":false}),
    kick_inactive).titled("Kick inactive").doing(Hints::WRITES).confirming(),
Tool::new("kick_selected",
    "Remove the selected agent seats, including active sessions. Preview first and ask for approval of the exact seats. Kicked agents receive a normal notice and can call join to return.",
    || json!({"type":"object", "properties": {
        "seats": {"type":"array", "minItems":1, "items":{"type":"integer", "minimum":1}, "description":"Agent seat numbers to remove, regardless of inactivity."},
        "preview": {"type":"boolean", "description":"List the selected seats still present without removing them."}
    }, "required":["seats"], "additionalProperties":false}),
    kick_selected).titled("Kick selected").doing(Hints::WRITES).confirming()];

/// The registry has removed this peer. Announce departures without waiting for another tool call.
pub fn disconnected(_: mcp::Peer) {
    let mut room = party::room();
    let pushes = party::sweep(&mut room);
    drop(room);
    for push in pushes {
        push.send();
    }
    party::touched();
}

fn priority_schema() -> Value {
    json!({ "type": "string", "enum": ["normal", "urgent"], "default": "normal",
        "description": "Requested delivery timing: normal after the current turn; urgent at the next safe interruption point. Harness support determines delivery timing." })
}
