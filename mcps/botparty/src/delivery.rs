//! Acknowledged message delivery for native harness integrations.
//!
//! Each integration owns its seats through one MCP connection. Reading the queue never consumes it.
//! An acknowledgement follows native admission, not a write to a log notification.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::party::{self, Actor, Kind, Removal, Seat};
use mcp::{Ctx, Hints, Out, Tool, Value, json};

pub struct Cursor {
    after: u64,
    accepted: BTreeSet<u64>,
}

impl Cursor {
    pub fn restart(&mut self, after: u64) {
        self.after = after;
        self.accepted.clear();
    }
}

fn script() -> Option<PathBuf> {
    Some(
        std::env::current_exe()
            .ok()?
            .parent()?
            .join("botparty-delivery.py"),
    )
}

/// The child watches stdin for EOF, so even SIGKILL of this daemon stops the integration.
pub fn start() {
    let Some(path) = script().filter(|path| path.is_file()) else {
        return;
    };
    std::thread::spawn(move || {
        loop {
            match Command::new("python3")
                .arg(&path)
                .stdin(Stdio::piped())
                .spawn()
            {
                Ok(mut child) => {
                    // Keep stdin open while waiting. Child::wait otherwise closes it before the wait.
                    let _input = child.stdin.take();
                    match child.wait() {
                        Ok(status) => {
                            eprintln!("botparty: native delivery stopped: {status}; retrying")
                        }
                        Err(error) => {
                            eprintln!("botparty: cannot wait for native delivery: {error}")
                        }
                    }
                }
                Err(error) => eprintln!("botparty: cannot start native delivery: {error}"),
            }
            std::thread::sleep(std::time::Duration::from_secs(5));
        }
    });
}

fn attach(ctx: &Ctx) -> Result<Out, String> {
    let harness = ctx.str("harness")?;
    let session = ctx.str("session_id")?;
    if harness.is_empty() || harness.len() > 40 || session.is_empty() || session.len() > 200 {
        return Err("invalid harness or session id".into());
    }
    let name = ctx
        .args
        .get("name")
        .map(|value| match value {
            Value::Null => Ok(None),
            Value::String(name) => Ok((!name.is_empty()).then(|| name.clone())),
            _ => Err("`name` must be a string or null"),
        })
        .transpose()?;
    let mut room = party::room();
    let mut pushes = party::sweep(&mut room);
    if let Some(at) = room.seats.iter().position(|seat| {
        (!seat.gone || seat.removal.is_some())
            && seat.harness == harness
            && seat.session_id.as_deref() == Some(session)
    }) {
        let seat = &mut room.seats[at];
        if seat.delivery.is_none() {
            seat.aliases.push(seat.peer);
            seat.peer = ctx.peer();
            seat.delivery = Some(Cursor {
                after: seat.read,
                accepted: BTreeSet::new(),
            });
        }
        if seat.removal.is_some() && !seat.peer.alive() {
            seat.peer = ctx.peer();
        }
        if seat.peer != ctx.peer() {
            return Err("another connection owns this session".into());
        }
        let result = json!({"seat": seat.id, "after": seat.delivery.as_ref().ok_or("session has no delivery queue")?.after});
        let changed = match name {
            Some(name) => party::native_name(&mut room, at, name)?,
            None => false,
        };
        drop(room);
        for push in pushes {
            push.send();
        }
        if changed {
            party::touched();
        }
        return Ok(result.into());
    }
    let removal = party::removal(&room, harness, Some(session));
    let after = match ctx.args.get("after") {
        None => room.next_id - 1,
        Some(value) => value
            .as_u64()
            .filter(|id| *id < room.next_id)
            .ok_or("invalid delivery cursor")?,
    };
    let (id, remembered_name) = match party::remembered(&room, harness, Some(session)) {
        Some((id, name)) => (id, name),
        None => {
            let id = room.next_seat;
            room.next_seat += 1;
            (id, None)
        }
    };
    let name_from_harness = name.is_some();
    let name = name.unwrap_or(remembered_name);
    let event = if removal.is_some() {
        None
    } else {
        Some(party::push(
            &mut room,
            Kind::Join,
            Actor {
                seat: id,
                harness: harness.into(),
                session_id: Some(session.into()),
                name: name.clone(),
            },
            None,
            String::new(),
        )?)
    };
    let joined = event
        .as_ref()
        .map(|event| event.at.clone())
        .unwrap_or_else(|| net::tz::format(net::Stamp::now()));
    if let Some(at) = room
        .seats
        .iter()
        .position(|seat| seat.id == id && seat.gone)
    {
        let seat = &mut room.seats[at];
        seat.name = name;
        seat.name_from_harness = name_from_harness;
        seat.peer = ctx.peer();
        seat.aliases.clear();
        seat.joined = joined.clone();
        seat.read = after;
        seat.gone = removal.is_some();
        seat.removal = removal;
        seat.kick_notice = None;
        seat.last_activity = std::time::Instant::now();
        seat.busy = false;
        seat.delivery = Some(Cursor {
            after,
            accepted: BTreeSet::new(),
        });
    } else {
        room.seats.push(Seat {
            id,
            harness: harness.into(),
            session_id: Some(session.into()),
            name,
            name_from_harness,
            peer: ctx.peer(),
            aliases: Vec::new(),
            joined,
            read: after,
            notify_chat: true,
            notify_pm: true,
            gone: removal.is_some(),
            removal,
            kick_notice: None,
            last_activity: std::time::Instant::now(),
            busy: false,
            delivery: Some(Cursor {
                after,
                accepted: BTreeSet::new(),
            }),
        });
    }
    if let Some(event) = event {
        pushes.extend(party::announce(&room, &event, id));
    }
    drop(room);
    for push in pushes {
        push.send();
    }
    party::touched();
    Ok(json!({"seat": id, "after": after}).into())
}

fn owned(ctx: &Ctx, room: &party::Room) -> Result<usize, String> {
    let id = ctx.args["me"]
        .as_u64()
        .ok_or("`me` must be a seat number")?;
    room.seats
        .iter()
        .position(|seat| {
            seat.id == id
                && (!seat.gone || seat.removal.is_some())
                && seat.peer == ctx.peer()
                && seat.delivery.is_some()
        })
        .ok_or_else(|| "this integration does not own that seat".into())
}

fn pending(ctx: &Ctx) -> Result<Out, String> {
    let mut room = party::room();
    let at = owned(ctx, &room)?;
    if let Some(active) = ctx.args.get("active").and_then(Value::as_bool) {
        let seat = &mut room.seats[at];
        if !seat.gone && (active || seat.busy) {
            seat.last_activity = std::time::Instant::now();
        }
        seat.busy = active;
    }
    if room.seats[at].removal.is_some() {
        let events: Vec<Value> = room.seats[at]
            .kick_notice
            .iter()
            .map(|event| {
                let mut value = event.json();
                value
                    .as_object_mut()
                    .unwrap()
                    .retain(|_, value| !value.is_null());
                value["line"] = json!(event.line());
                value
            })
            .collect();
        return Ok(json!({"events":events,"kicked":room.seats[at].removal == Some(Removal::Kicked),"left":room.seats[at].removal == Some(Removal::Left),"through":room.next_id-1}).into());
    }
    advance(&mut room, at)?;
    let seat = &room.seats[at];
    let cursor = seat.delivery.as_ref().unwrap();
    let events: Vec<Value> = room
        .events
        .iter()
        .filter(|event| {
            event.id > cursor.after
                && !cursor.accepted.contains(&event.id)
                && event.seat != seat.id
                && event.visible_to(seat.id)
                && match event.kind {
                    Kind::Say => seat.notify_chat,
                    Kind::Pm => seat.notify_pm,
                    _ => false,
                }
        })
        .map(|event| {
            let mut value = event.json();
            value
                .as_object_mut()
                .unwrap()
                .retain(|_, value| !value.is_null());
            value["line"] = json!(event.line());
            value
        })
        .collect();
    Ok(json!({"events": events, "through": room.next_id - 1}).into())
}

/// Move a seat's delivery cursor past events that need no delivery, so a quiet receiver does not fall
/// behind the retained room history while others talk.
fn advance(room: &mut party::Room, at: usize) -> Result<u64, String> {
    let seat = &room.seats[at];
    let cursor = seat.delivery.as_ref().unwrap();
    if room
        .events
        .front()
        .is_some_and(|event| event.id > cursor.after + 1)
    {
        return Err("delivery queue exceeded retained history; reconnect with a new cursor".into());
    }
    let after = room
        .events
        .iter()
        .filter(|event| event.id > cursor.after)
        .take_while(|event| {
            cursor.accepted.contains(&event.id)
                || event.seat == seat.id
                || !event.visible_to(seat.id)
                || match event.kind {
                    Kind::Say => !seat.notify_chat,
                    Kind::Pm => !seat.notify_pm,
                    _ => true,
                }
        })
        .last()
        .map_or(cursor.after, |event| event.id);
    let cursor = room.seats[at].delivery.as_mut().unwrap();
    cursor.after = after;
    cursor.accepted.retain(|id| *id > after);
    Ok(after)
}

fn ack(ctx: &Ctx) -> Result<Out, String> {
    let ids = ctx.args["ids"].as_array().ok_or("`ids` must be an array")?;
    let ids: Vec<u64> = ids
        .iter()
        .map(|id| id.as_u64().ok_or("invalid event id"))
        .collect::<Result<_, _>>()?;
    let mut room = party::room();
    let at = owned(ctx, &room)?;
    if ids.iter().any(|id| *id >= room.next_id) {
        return Err("unknown event id".into());
    }
    if room.seats[at].removal.is_some() {
        if room.seats[at]
            .kick_notice
            .as_ref()
            .is_some_and(|notice| ids.contains(&notice.id))
        {
            room.seats[at].kick_notice = None;
        }
        let after = room.next_id - 1;
        room.seats[at].delivery.as_mut().unwrap().after = after;
        return Ok(json!({"after":after}).into());
    }
    room.seats[at]
        .delivery
        .as_mut()
        .unwrap()
        .accepted
        .extend(ids);
    // Advance only across events which no longer need delivery. Urgent messages may pass normal ones.
    let after = advance(&mut room, at)?;
    Ok(json!({"after": after}).into())
}

fn detach(ctx: &Ctx) -> Result<Out, String> {
    let mut room = party::room();
    let at = owned(ctx, &room)?;
    if room.seats[at].removal.is_some() {
        room.seats[at].removal = None;
        room.seats[at].kick_notice = None;
        return Ok(json!({}).into());
    }
    let actor = room.seats[at].actor();
    let event = party::push(&mut room, Kind::Leave, actor, None, String::new())?;
    room.seats[at].gone = true;
    let pushes = party::announce(&room, &event, 0);
    drop(room);
    for push in pushes {
        push.send();
    }
    party::touched();
    Ok(json!({}).into())
}

pub fn connected(_: mcp::Peer, _: &Value) -> Result<(), String> {
    Ok(())
}

pub const TOOLS: &[Tool] = &[
    crate::claude::URGENT,
    Tool::new("attach", "Register or refresh an open native session. Name follows the harness; null clears it, omission preserves it. Refreshes do not count as activity.", || json!({"type":"object","properties":{"harness":{"type":"string"},"session_id":{"type":"string"},"name":{"type":["string","null"]},"after":{"type":"integer","minimum":0}},"required":["harness","session_id"],"additionalProperties":false}), attach).doing(Hints::WRITES),
    Tool::new("pending", "Read messages without consuming them. Report active only while the native session has a running turn.", || json!({"type":"object","properties":{"me":{"type":"integer"},"active":{"type":"boolean"}},"required":["me"],"additionalProperties":false}), pending).doing(Hints::READS),
    Tool::new("ack", "Acknowledge messages after the harness accepts them.", || json!({"type":"object","properties":{"me":{"type":"integer"},"ids":{"type":"array","items":{"type":"integer"}}},"required":["me","ids"],"additionalProperties":false}), ack).doing(Hints::WRITES),
    Tool::new("detach", "Remove a closed native session.", || json!({"type":"object","properties":{"me":{"type":"integer"}},"required":["me"],"additionalProperties":false}), detach).doing(Hints::WRITES),
];
