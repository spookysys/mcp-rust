//! What the two doors do. Each function reads its arguments, asks the server, and answers.
//!
//! No function here keeps anything. A read is a request to the server every time, because this backend
//! keeps no copy of the calendar: what it reports is what is there now, and an event somebody added on
//! their phone a second ago is in the next answer without anything having to notice it arrived. The
//! cost is that every one of these needs the network, which is why they are all on doors of their own
//! and why the status card is built from settings alone.

use mcp::{Ctx, Out, Value, json};
use net::Stamp;
use net::date::When;
use net::http::Url;
use net::tz;

use crate::config;
use crate::dav::{self, Dav, Object, Only};
use crate::ical::{self, Component, Event, NEEDS_ACTION, Prop, TODO_STATUSES, Todo};

// ---- reading arguments ----------------------------------------------------------------------------

/// The calendar a tool was pointed at.
///
/// The URL comes from a tool argument, so it could name any host. It is checked against the configured
/// server before anything is sent; see [`crate::dav`]. Parsing it here means a typo is refused with a
/// message about the URL rather than a connection failure.
fn calendar(ctx: &Ctx) -> Result<Url, String> {
    let text = ctx.str("calendar")?;
    Url::parse(text).map_err(|e| {
        format!(
            "`{text}` is not a calendar URL: {e}. Use one of the URLs `list_calendars` returns."
        )
    })
}

/// A required ISO 8601 argument: a day, or a time. See [`tz::parse`] for how each is read.
fn time(ctx: &Ctx, key: &str) -> Result<When, String> {
    let text = ctx.str(key)?;
    tz::parse(text).map_err(|e| {
        format!(
            "`{key}`: {e}. Write it as 2026-08-21T14:30 for local time, or with a Z, or as 2026-08-21 \
             for a whole day."
        )
    })
}

/// An optional ISO 8601 argument. Present but unreadable is an error, not a silent `None`.
fn opt_time(ctx: &Ctx, key: &str) -> Result<Option<When>, String> {
    match ctx.opt_str(key) {
        None => Ok(None),
        Some(text) => tz::parse(text).map(Some).map_err(|e| {
            format!(
                "`{key}`: {e}. Write it as 2026-08-21T14:30 for local time, or with a Z, or as \
                 2026-08-21 for a whole day."
            )
        }),
    }
}

/// Refuse a span that ends before it starts, or that mixes a day with a time.
///
/// Both ends of a whole-day event are days, and both ends of a timed one are times. A day and a time
/// together would need a midnight to compare them, and the object could not be written either way.
fn check_span(start: When, end: When) -> Result<(), String> {
    match (start, end) {
        (When::Day(from), When::Day(to)) if to < from => Err("`end` is before `start`".to_owned()),
        (When::At(from), When::At(to)) if to < from => Err("`end` is before `start`".to_owned()),
        (When::Day(_), When::At(_)) | (When::At(_), When::Day(_)) => Err(
            "`start` and `end` must both be days, such as 2026-08-21, for a whole-day event, or both \
             be times"
                .to_owned(),
        ),
        _ => Ok(()),
    }
}

/// An optional text argument, with empty text meaning "clear this field".
fn opt_text(ctx: &Ctx, key: &str) -> Option<String> {
    ctx.opt_str(key).map(|text| text.trim().to_owned())
}

/// A fresh identifier for something being created: a version 4 UUID, from the kernel's random source.
///
/// A UID must be unique across every calendar the person has, for ever, because a server keys objects
/// by it and a collision overwrites somebody's appointment. Random 122 bits is the standard answer.
fn new_uid() -> Result<String, String> {
    use std::io::Read;

    // Exactly sixteen bytes. `/dev/urandom` is an endless stream, so anything that reads it to the end
    // never returns.
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut bytes))
        .map_err(|e| format!("cannot read random bytes to make an identifier: {e}"))?;

    // Version 4 and the variant bits, which is what makes it a UUID rather than sixteen random bytes.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

/// Build an `RRULE` value from the structured recurrence a tool takes.
///
/// `start` is the event's start, because RFC 5545 ties `UNTIL` to it: a day for a whole-day event,
/// and otherwise a UTC time. The parts are written in the order RFC 5545 lists them, which no server
/// requires and every human reading the raw calendar will thank you for.
fn rrule(value: &Value, start: When) -> Result<String, String> {
    let mut parts = Vec::new();

    let freq = value
        .get("freq")
        .and_then(Value::as_str)
        .ok_or("a recurrence needs `freq`: DAILY, WEEKLY, MONTHLY, or YEARLY")?
        .to_ascii_uppercase();
    if !["DAILY", "WEEKLY", "MONTHLY", "YEARLY"].contains(&freq.as_str()) {
        return Err(format!(
            "`{freq}` is not a frequency; use DAILY, WEEKLY, MONTHLY, or YEARLY"
        ));
    }
    parts.push(format!("FREQ={freq}"));

    if let Some(interval) = value.get("interval").and_then(Value::as_i64) {
        if interval < 1 {
            return Err("`interval` must be at least 1".to_owned());
        }
        parts.push(format!("INTERVAL={interval}"));
    }
    // COUNT and UNTIL both say when it stops, and RFC 5545 forbids having both.
    let count = value.get("count").and_then(Value::as_i64);
    let until = value.get("until").and_then(Value::as_str);
    if count.is_some() && until.is_some() {
        return Err("a recurrence may have `count` or `until`, not both".to_owned());
    }
    if let Some(count) = count {
        if count < 1 {
            return Err("`count` must be at least 1".to_owned());
        }
        parts.push(format!("COUNT={count}"));
    }
    if let Some(until) = until {
        let until = tz::parse(until).map_err(|e| format!("`until`: {e}"))?;
        let last = match (start, until) {
            (When::Day(_), until) => until.date().ical(),
            (When::At(_), When::At(instant)) => instant.ical(),
            // "Stop after this date" includes that day, so the rule ends at its last second here.
            (When::At(_), When::Day(day)) => {
                Stamp::from_unix(When::Day(day.plus_days(1)).instant().unix() - 1).ical()
            }
        };
        parts.push(format!("UNTIL={last}"));
    }

    for (key, name) in [
        ("byday", "BYDAY"),
        ("bymonthday", "BYMONTHDAY"),
        ("bymonth", "BYMONTH"),
    ] {
        let Some(list) = value.get(key).and_then(Value::as_array) else {
            continue;
        };
        if list.is_empty() {
            continue;
        }
        let written: Vec<String> = list
            .iter()
            .map(|item| match item {
                Value::String(text) => Ok(text.to_ascii_uppercase()),
                Value::Number(number) => Ok(number.to_string()),
                other => Err(format!(
                    "`{key}` holds {other}, which is neither a word nor a number"
                )),
            })
            .collect::<Result<_, _>>()?;
        parts.push(format!("{name}={}", written.join(",")));
    }

    Ok(parts.join(";"))
}

/// The object carrying exactly `uid`, wherever the server keeps it, and its parsed tree.
///
/// The server is asked which object holds the uid, because a server may file an object anywhere in
/// the collection, and only the server knows. Its answer is a substring match, so each object is
/// checked for the uid itself before it is trusted: an object that will not parse, or that carries a
/// longer uid, is not the one.
fn locate(
    dav: &mut Dav,
    calendar: &Url,
    component: &str,
    uid: &str,
) -> Result<Option<(Object, Component)>, String> {
    for object in dav.by_uid(calendar, component, uid)? {
        if let Ok(parsed) = ical::parse(&object.data)
            && parsed.has(component, uid)
        {
            return Ok(Some((object, parsed)));
        }
    }
    Ok(None)
}

/// Change the object carrying the `uid` argument: find it, let `apply` set what changes on its block,
/// and write the whole tree back to where the server keeps it, on condition that nobody else changed
/// it in between. `apply` answers what the tool reports.
///
/// CalDAV has no partial update, so the whole object goes back. Everything `apply` does not touch goes
/// back as it came: the alarm, the attendees, a moved instance of a repeating event.
fn rewrite(
    ctx: &Ctx,
    component: &str,
    noun: &str,
    apply: impl FnOnce(&mut Component) -> Result<Value, String>,
) -> Result<Out, String> {
    let calendar = calendar(ctx)?;
    let uid = ctx.str("uid")?.to_owned();
    config::with_server(|dav| {
        let (object, mut tree) = locate(dav, &calendar, component, &uid)?
            .ok_or_else(|| format!("there is no {noun} `{uid}` in this calendar"))?;
        let block = tree
            .find_mut(component, &uid)
            .ok_or_else(|| format!("`{uid}` is only a moved instance of a repeating {noun}"))?;
        let reply = apply(block)?;
        block.set(Prop::plain("DTSTAMP", &Stamp::now().ical()));

        let only = object.etag.map_or(Only::Whatever, Only::IfUnchanged);
        dav.put(&calendar.join(&object.href)?, &ical::write(&tree), only)?;
        Ok(reply.into())
    })
}

/// Remove the object carrying the `uid` argument, on condition that nobody else changed it since it
/// was found. Finding it first is what keeps a delete from removing whatever else happened to be at
/// the guessed path.
fn remove(ctx: &Ctx, component: &str, noun: &str) -> Result<Out, String> {
    let calendar = calendar(ctx)?;
    let uid = ctx.str("uid")?.to_owned();
    config::with_server(|dav| {
        let (object, _) = locate(dav, &calendar, component, &uid)?
            .ok_or_else(|| format!("there is no {noun} `{uid}` in this calendar"))?;
        dav.delete(&calendar.join(&object.href)?, object.etag.as_deref())
    })?;
    Ok(format!("{noun} `{uid}` is gone").into())
}

/// Set a TEXT property from an optional argument: absent leaves it, empty text removes it, which is
/// the only way to take a description off an event once it is set.
fn set_text(block: &mut Component, name: &str, value: Option<String>) {
    match value {
        None => {}
        Some(text) if text.is_empty() => block.remove(name),
        Some(text) => block.set(Prop::text(name, &text)),
    }
}

// ---- calendars ------------------------------------------------------------------------------------

/// Every calendar in the account.
pub fn list_calendars(_: &Ctx) -> Result<Out, String> {
    let calendars = config::with_server(Dav::calendars)?;
    // The clock, reported here because this is the call every other tool needs first anyway. Without
    // it a caller asked for "tomorrow at 12:30" has to guess both today's date and the zone.
    let now = Stamp::now();
    let (zone, _) = tz::here(now);
    Ok(json!({
        "now": tz::format(now),
        "timezone": zone,
        "calendars": calendars.iter().map(|calendar| json!({
            "calendar": calendar.url.text(),
            "name": calendar.name,
            "holds": calendar.components,
            "color": calendar.color,
        })).collect::<Vec<_>>(),
    })
    .into())
}

pub fn list_calendars_out() -> Value {
    json!({
        "type": "object",
        "properties": {
            "now": { "type": "string", "description": "This machine's clock, so a relative time can be worked out." },
            "timezone": { "type": "string", "description": "The zone every time in this backend is written in." },
            "calendars": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "calendar": { "type": "string", "description": "Pass this back as `calendar` to every other tool." },
                        "name": { "type": "string" },
                        "holds": { "type": "array", "items": { "type": "string" }, "description": "VEVENT, VTODO, or both." },
                        "color": { "type": ["string", "null"] },
                    },
                    "required": ["calendar", "name", "holds"],
                },
            },
        },
        "required": ["now", "timezone", "calendars"],
    })
}

// ---- events ---------------------------------------------------------------------------------------

/// One event as a tool reports it.
fn event_json(event: &Event) -> Value {
    let mut out = json!({
        "uid": event.uid,
        "summary": event.summary,
        "start": tz::format(event.start),
        "end": tz::format(event.end),
    });
    for (key, value) in [
        ("description", event.description.clone()),
        ("location", event.location.clone()),
        ("status", event.status.clone()),
        ("repeats", event.rrule.clone()),
    ] {
        if let Some(value) = value {
            out[key] = json!(value);
        }
    }
    out
}

/// The events between two instants.
pub fn list_events(ctx: &Ctx) -> Result<Out, String> {
    let calendar = calendar(ctx)?;
    let from = time(ctx, "from")?.instant();
    let to = time(ctx, "to")?.instant();
    if to < from {
        return Err("`to` is before `from`".to_owned());
    }

    let objects = config::with_server(|dav| dav.objects(&calendar, "VEVENT", Some((from, to))))?;
    // A single object that will not parse is skipped rather than losing the listing, and counted, so a
    // calendar that has one is not silently short an event. The count is taken in this one pass: parsing
    // every object twice doubled the iCalendar work of a listing.
    let mut unreadable = 0usize;
    let mut events: Vec<Event> = objects
        .iter()
        .filter_map(|object| match ical::parse(&object.data) {
            Ok(calendar) => Some(ical::events(&calendar)),
            Err(_) => {
                unreadable += 1;
                None
            }
        })
        .flatten()
        .collect();
    events.sort_by_key(|event| event.start.instant());
    let mut out = json!({
        "events": events.iter().map(event_json).collect::<Vec<_>>(),
        "count": events.len(),
    });
    if unreadable > 0 {
        out["unreadable"] = json!(unreadable);
    }
    Ok(out.into())
}

/// Add an event.
pub fn create_event(ctx: &Ctx) -> Result<Out, String> {
    let calendar = calendar(ctx)?;
    let start = time(ctx, "start")?;
    let end = time(ctx, "end")?;
    check_span(start, end)?;
    let event = Event {
        uid: new_uid()?,
        summary: ctx.str("summary")?.to_owned(),
        description: opt_text(ctx, "description"),
        location: opt_text(ctx, "location"),
        status: None,
        start,
        end,
        rrule: ctx
            .args
            .get("repeats")
            .filter(|v| !v.is_null())
            .map(|value| rrule(value, start))
            .transpose()?,
    };

    let url = dav::object_url(&calendar, &event.uid)?;
    let body = ical::build_event(&event);
    config::with_server(|dav| dav.put(&url, &body, Only::IfAbsent))?;

    Ok(json!({ "uid": event.uid, "calendar": calendar.text() }).into())
}

/// Change an event. Only the fields given are changed; the rest of the event is left as it is.
pub fn update_event(ctx: &Ctx) -> Result<Out, String> {
    let summary = opt_text(ctx, "summary");
    let description = opt_text(ctx, "description");
    let location = opt_text(ctx, "location");
    let start = opt_time(ctx, "start")?;
    let end = opt_time(ctx, "end")?;
    let repeats = ctx.args.get("repeats").filter(|v| !v.is_null()).cloned();

    rewrite(ctx, "VEVENT", "event", |block| {
        let was = ical::event(block).ok_or("this event has no start")?;
        let now_start = start.unwrap_or(was.start);
        check_span(now_start, end.unwrap_or(was.end))?;

        set_text(block, "SUMMARY", summary);
        set_text(block, "DESCRIPTION", description);
        set_text(block, "LOCATION", location);
        if let Some(start) = start {
            block.set(Prop::time("DTSTART", start));
        }
        if let Some(end) = end {
            // An end given as a time replaces one given as a length.
            block.set(Prop::time("DTEND", end));
            block.remove("DURATION");
        }
        // The rule is built after the start is known, because `UNTIL` takes its form from the start.
        if let Some(repeats) = &repeats {
            block.set(Prop::plain("RRULE", &rrule(repeats, now_start)?));
        }
        Ok(json!({ "uid": was.uid }))
    })
}

/// Remove an event.
pub fn delete_event(ctx: &Ctx) -> Result<Out, String> {
    remove(ctx, "VEVENT", "event")
}

// ---- tasks ----------------------------------------------------------------------------------------

/// One task as a tool reports it.
fn todo_json(todo: &Todo) -> Value {
    let mut out = json!({ "uid": todo.uid, "summary": todo.summary, "status": todo.status });
    for (key, value) in [
        ("due", todo.due.map(tz::format)),
        ("start", todo.start.map(tz::format)),
        ("completed", todo.completed.map(tz::format)),
        ("description", todo.description.clone()),
        ("location", todo.location.clone()),
    ] {
        if let Some(value) = value {
            out[key] = json!(value);
        }
    }
    out
}

/// The tasks a task list is sorted by: what somebody dragged into order, then what is due soonest,
/// then alphabetically. A list where nobody has dragged anything falls straight through to the due
/// date, so the one rule serves both "I arranged these" and "show me by deadline".
fn task_order(todo: &Todo) -> (i64, i64, String) {
    (
        todo.sort_order.unwrap_or(i64::MAX),
        todo.due.map_or(i64::MAX, |due| due.instant().unix()),
        todo.summary.to_lowercase(),
    )
}

/// The tasks in a calendar, filtered and paged here because a server cannot filter by status.
pub fn list_todos(ctx: &Ctx) -> Result<Out, String> {
    let calendar = calendar(ctx)?;
    let wanted = ctx.opt_str("status").unwrap_or("OPEN").to_ascii_uppercase();
    if wanted != "OPEN" && wanted != "ALL" && !TODO_STATUSES.contains(&wanted.as_str()) {
        return Err(format!(
            "`{wanted}` is not a status filter. Use OPEN, ALL, or one of {}.",
            TODO_STATUSES.join(", ")
        ));
    }
    let due_after = opt_time(ctx, "due_after")?.map(When::instant);
    let due_before = opt_time(ctx, "due_before")?.map(When::instant);
    let limit = ctx
        .args
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(50)
        .clamp(1, 500) as usize;
    let offset = ctx
        .args
        .get("offset")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0) as usize;

    let objects = config::with_server(|dav| dav.objects(&calendar, "VTODO", None))?;
    let mut todos: Vec<Todo> = objects
        .iter()
        .filter_map(|object| ical::parse(&object.data).ok())
        .flat_map(|calendar| ical::todos(&calendar))
        .filter(|todo| match wanted.as_str() {
            "ALL" => true,
            "OPEN" => todo.status == NEEDS_ACTION || todo.status == "IN-PROCESS",
            exact => todo.status == exact,
        })
        .filter(|todo| {
            if due_after.is_none() && due_before.is_none() {
                return true;
            }
            // A task with no due date is not in any due window. Including it would put every undated
            // task in the answer to "what is due this week", which is the opposite of the question.
            let Some(due) = todo.due.map(When::instant) else {
                return false;
            };
            due_after.is_none_or(|after| due >= after)
                && due_before.is_none_or(|before| due <= before)
        })
        .collect();
    todos.sort_by_key(task_order);

    let total = todos.len();
    Ok(json!({
        "todos": todos.iter().skip(offset).take(limit).map(todo_json).collect::<Vec<_>>(),
        "total": total,
        "limit": limit,
        "offset": offset,
    })
    .into())
}

/// Add a task.
pub fn create_todo(ctx: &Ctx) -> Result<Out, String> {
    let calendar = calendar(ctx)?;
    let status = ctx
        .opt_str("status")
        .unwrap_or(NEEDS_ACTION)
        .to_ascii_uppercase();
    if !TODO_STATUSES.contains(&status.as_str()) {
        return Err(format!(
            "`{status}` is not a status; use one of {}",
            TODO_STATUSES.join(", ")
        ));
    }

    let todo = Todo {
        uid: new_uid()?,
        summary: ctx.str("summary")?.to_owned(),
        description: opt_text(ctx, "description"),
        location: opt_text(ctx, "location"),
        completed: if status == "COMPLETED" {
            Some(Stamp::now())
        } else {
            None
        },
        status,
        due: opt_time(ctx, "due")?,
        start: opt_time(ctx, "start")?,
        sort_order: None,
    };

    let url = dav::object_url(&calendar, &todo.uid)?;
    let body = ical::build_todo(&todo);
    config::with_server(|dav| dav.put(&url, &body, Only::IfAbsent))?;

    Ok(json!({ "uid": todo.uid, "calendar": calendar.text() }).into())
}

/// Change a task, or mark it done. `complete_todo` is the shorter way to do the second.
pub fn update_todo(ctx: &Ctx) -> Result<Out, String> {
    let status = match ctx.opt_str("status") {
        None => None,
        Some(given) => {
            let status = given.to_ascii_uppercase();
            if !TODO_STATUSES.contains(&status.as_str()) {
                return Err(format!(
                    "`{given}` is not a status; use one of {}",
                    TODO_STATUSES.join(", ")
                ));
            }
            Some(status)
        }
    };
    change_todo(ctx, status)
}

/// Mark a task done, and record when.
pub fn complete_todo(ctx: &Ctx) -> Result<Out, String> {
    change_todo(ctx, Some("COMPLETED".to_owned()))
}

/// The body both `update_todo` and `complete_todo` run.
fn change_todo(ctx: &Ctx, status: Option<String>) -> Result<Out, String> {
    let summary = opt_text(ctx, "summary");
    let description = opt_text(ctx, "description");
    let location = opt_text(ctx, "location");
    let due = opt_time(ctx, "due")?;
    let start = opt_time(ctx, "start")?;

    rewrite(ctx, "VTODO", "task", |block| {
        let was = ical::todo(block).ok_or("this task has no uid")?;
        set_text(block, "SUMMARY", summary);
        set_text(block, "DESCRIPTION", description);
        set_text(block, "LOCATION", location);
        if let Some(due) = due {
            block.set(Prop::time("DUE", due));
        }
        if let Some(start) = start {
            block.set(Prop::time("DTSTART", start));
        }
        let status = status.unwrap_or(was.status);
        block.set(Prop::plain("STATUS", &status));
        // RFC 5545 pairs a completed task with the time it was completed. Keeping the two in step
        // here is what stops a task that reads as done but has no completion time, which is the
        // state a task list shows as still open.
        ical::set_completed(
            block,
            match status.as_str() {
                "COMPLETED" => was.completed.or_else(|| Some(Stamp::now())),
                _ => None,
            },
        );
        Ok(json!({ "uid": was.uid, "status": status }))
    })
}

/// Remove a task.
pub fn delete_todo(ctx: &Ctx) -> Result<Out, String> {
    remove(ctx, "VTODO", "task")
}

// ---- the admin door -------------------------------------------------------------------------------

/// Set which server this backend talks to and who it says it is.
pub fn set_server(ctx: &Ctx) -> Result<Out, String> {
    let account = config::set_account(ctx.str("url")?, ctx.str("user")?)?;
    mcp::changed(mcp::STATUS);
    Ok(format!(
        "the calendar account is now {} at {}. {}",
        account.user,
        account.url.text(),
        match mcp::secret::present(config::SERVICE, &account.user) {
            Ok(true) => "A password for it is already in the keyring.",
            Ok(false) => "Set a password with `set_password` before using it.",
            // Telling somebody to set a password we could not check for would have them replace a
            // working one with whatever they remember.
            Err(_) =>
                "The keyring could not be read, so unlock it to find out whether it holds a \
                       password for this account.",
        }
    )
    .into())
}

/// Put the password in the keyring. Nothing ever reads it back out.
pub fn set_password(ctx: &Ctx) -> Result<Out, String> {
    config::set_password(ctx.str("password")?)?;
    mcp::changed(mcp::STATUS);
    Ok("the password is in the keyring. Use `test_connection` to check it.".into())
}

/// Connect and report what is there. This is the one round trip that proves the settings work.
pub fn test_connection(_: &Ctx) -> Result<Out, String> {
    let calendars = config::with_server(Dav::calendars)?;
    Ok(json!({
        "reached": true,
        "calendars": calendars.len(),
        "names": calendars.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
    })
    .into())
}

/// Change the switches for the tools that change something. The lib announces the changed tool list
/// to the calendar door's connections on its own.
pub fn offer_tools(ctx: &Ctx) -> Result<Out, String> {
    let now = crate::offered::set(ctx.args)?;
    mcp::changed(mcp::STATUS);
    Ok(crate::offered::describe(now).into())
}

/// Offer the task tools, or stop offering them.
pub fn offer_tasks(ctx: &Ctx) -> Result<Out, String> {
    let offered = ctx
        .args
        .get("tasks")
        .and_then(Value::as_bool)
        .ok_or("`tasks` is required and must be true or false")?;

    crate::offered::set_tasks(offered)?;
    mcp::changed(mcp::STATUS);
    Ok(if offered {
        "the task tools are on the calendar door again".into()
    } else {
        "the task tools have left the calendar door. The tasks themselves are untouched on the \
         server; this daemon simply stops offering to read them."
            .into()
    })
}

/// Forget the account and remove its password from the keyring.
pub fn forget(_: &Ctx) -> Result<Out, String> {
    config::forget()?;
    mcp::changed(mcp::STATUS);
    Ok("the calendar account and its password are gone".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_identifier_looks_like_a_uuid_and_is_not_the_last_one() {
        let uid = new_uid().expect("a uid");
        assert_eq!(uid.len(), 36, "{uid}");
        assert_eq!(
            uid.split('-').map(str::len).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12],
            "{uid}"
        );
        assert!(
            uid.starts_with(|_: char| true) && uid.as_bytes()[14] == b'4',
            "version 4: {uid}"
        );
        assert!(
            matches!(uid.as_bytes()[19], b'8' | b'9' | b'a' | b'b'),
            "variant: {uid}"
        );
        assert_ne!(uid, new_uid().expect("another"));
        // And it is a UID a server will take back as a path segment.
        assert!(dav::safe_uid(&uid).is_ok());
    }

    /// A start for a rule to hang on: a timed one, and a whole-day one.
    fn timed() -> When {
        tz::parse("2026-08-21T12:00:00Z").expect("a time")
    }
    fn whole_day() -> When {
        tz::parse("2026-08-21").expect("a day")
    }

    #[test]
    fn a_recurrence_is_written_in_the_order_the_standard_lists() {
        let every_other_friday = json!({ "freq": "weekly", "interval": 2, "byday": ["FR"] });
        assert_eq!(
            rrule(&every_other_friday, timed()).expect("a rule"),
            "FREQ=WEEKLY;INTERVAL=2;BYDAY=FR"
        );

        let three_days = json!({ "freq": "DAILY", "count": 3 });
        assert_eq!(
            rrule(&three_days, timed()).expect("a rule"),
            "FREQ=DAILY;COUNT=3"
        );

        let until =
            json!({ "freq": "MONTHLY", "until": "2026-12-31T00:00:00Z", "bymonthday": [1, 15] });
        assert_eq!(
            rrule(&until, timed()).expect("a rule"),
            "FREQ=MONTHLY;UNTIL=20261231T000000Z;BYMONTHDAY=1,15"
        );
    }

    /// RFC 5545 ties `UNTIL` to `DTSTART`: a day for a whole-day event, a UTC time otherwise. And
    /// "stop after this date" includes the day named, so a bare date on a timed rule becomes the last
    /// second of that day here.
    #[test]
    fn until_takes_its_form_from_the_start() {
        let rule = json!({ "freq": "DAILY", "until": "2026-12-31" });
        assert_eq!(
            rrule(&rule, whole_day()).expect("a rule"),
            "FREQ=DAILY;UNTIL=20261231"
        );
        let timed_until = rrule(&rule, timed()).expect("a rule");
        assert!(timed_until.ends_with('Z'), "{timed_until}");
        if tz::local_zone().as_deref() == Some("Europe/Berlin") {
            assert_eq!(timed_until, "FREQ=DAILY;UNTIL=20261231T225959Z");
        }
        // A time given for a whole-day rule is the day it falls on here.
        assert_eq!(
            rrule(
                &json!({ "freq": "DAILY", "until": "2026-12-31T12:00:00Z" }),
                whole_day()
            )
            .expect("a rule"),
            "FREQ=DAILY;UNTIL=20261231"
        );
    }

    #[test]
    fn a_recurrence_that_cannot_mean_anything_is_refused() {
        assert!(rrule(&json!({}), timed()).unwrap_err().contains("freq"));
        assert!(
            rrule(&json!({ "freq": "HOURLY" }), timed())
                .unwrap_err()
                .contains("HOURLY")
        );
        assert!(
            rrule(
                &json!({ "freq": "DAILY", "count": 3, "until": "2026-01-01T00:00:00Z" }),
                timed()
            )
            .unwrap_err()
            .contains("not both")
        );
        assert!(
            rrule(&json!({ "freq": "DAILY", "interval": 0 }), timed())
                .unwrap_err()
                .contains("interval")
        );
    }

    /// A whole-day event has two days, a timed one two times, and the two kinds never mix.
    #[test]
    fn a_span_is_two_days_or_two_times() {
        assert!(check_span(whole_day(), tz::parse("2026-08-22").expect("a day")).is_ok());
        assert!(check_span(timed(), timed()).is_ok());
        assert!(
            check_span(whole_day(), timed())
                .unwrap_err()
                .contains("both")
        );
        assert!(
            check_span(tz::parse("2026-08-22").expect("a day"), whole_day())
                .unwrap_err()
                .contains("before")
        );
    }

    /// The order a task list shows: dragged order first, then what is due soonest, then by name.
    #[test]
    fn tasks_sort_by_hand_then_by_deadline_then_by_name() {
        let task = |summary: &str, order: Option<i64>, due: Option<&str>| Todo {
            uid: summary.to_owned(),
            summary: summary.to_owned(),
            description: None,
            location: None,
            status: NEEDS_ACTION.to_owned(),
            due: due.map(|d| tz::parse(d).expect("a date")),
            start: None,
            completed: None,
            sort_order: order,
        };
        let mut todos = [
            task("zebra", None, None),
            task("apple", None, None),
            task("due later", None, Some("2026-12-01T00:00:00Z")),
            task("due sooner", None, Some("2026-09-01T00:00:00Z")),
            task("dragged to the top", Some(1), Some("2027-01-01T00:00:00Z")),
        ];
        todos.sort_by_key(task_order);

        let order: Vec<&str> = todos.iter().map(|t| t.summary.as_str()).collect();
        assert_eq!(
            order,
            [
                "dragged to the top",
                "due sooner",
                "due later",
                "apple",
                "zebra"
            ]
        );
    }
}
