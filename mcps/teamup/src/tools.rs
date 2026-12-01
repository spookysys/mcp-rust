//! What the two doors do. Each function reads its arguments, asks Teamup, and answers.
//!
//! Nothing is kept here. Every read is a request, so what a tool reports is what is on Teamup at that
//! moment, and an event added on a phone a second ago needs no sync to show up. The cost is that all of
//! these need the network, which is why the status card is built from settings alone.

use mcp::{Ctx, Out, Value, json};
use net::Stamp;
use net::date::When;
use net::tz;

use crate::api::Teamup;
use crate::config;

// ---- the calendar door -----------------------------------------------------------------------------

/// Which calendar a tool acts on: a key exactly as `list_calendars` returned it, which is also the
/// check that keeps a key read out of a mail from reaching the API.
fn calendar(ctx: &Ctx) -> Result<String, String> {
    let given = ctx.str("calendar")?;
    let keys = config::setup()?.calendars;
    if keys.iter().any(|key| key == given) {
        return Ok(given.to_owned());
    }
    Err(format!(
        "no calendar `{given}` is set up in this daemon. Call `list_calendars` for the ones that are, \
         and add a missing one with `add_calendar` on the admin door."
    ))
}

/// Every calendar this daemon is set up with, as Teamup names it.
///
/// The key comes from the settings, and the name and the sub-calendars from the server, because a name
/// a person has changed on their phone should be the one an agent reads back. The key is what every
/// other tool takes, so it is under the name `calendar`, the way the URLs the other backends hand out
/// are.
pub fn list_calendars(_: &Ctx) -> Result<Out, String> {
    let keys = config::setup()?.calendars;
    let calendars = config::with_teamup(|teamup| {
        keys.iter()
            .map(|key| {
                let said = teamup.configuration(key)?;
                Ok::<_, String>(json!({
                    "calendar": key,
                    "name": calendar_name(&said, key),
                    // Teamup splits a calendar into named sub-calendars, and an event sits in one of
                    // them; a caller creating an event picks one by id or name.
                    "subcalendars": active_subcalendars(&said),
                }))
            })
            .collect::<Result<Vec<_>, String>>()
    })?;

    // The clock, reported here because this is the call every other tool needs first anyway. Without it
    // a caller asked for "tomorrow at 12:30" has to guess both today's date and the zone.
    let now = Stamp::now();
    let (zone, _) = tz::here(now);
    Ok(json!({
        "now": tz::format(now),
        "timezone": zone,
        "calendars": calendars,
    })
    .into())
}

/// The calendar's name as the server says it, or the key when the answer did not carry one.
///
/// Teamup puts it in `configuration.identity.title`; the share link's own name is the fallback.
fn calendar_name(said: &Value, key: &str) -> String {
    said.pointer("/configuration/identity/title")
        .or_else(|| said.pointer("/configuration/link/name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(key)
        .to_owned()
}

/// The active sub-calendars of a configuration answer, as `id` and `name`.
///
/// Teamup splits a calendar into named sub-calendars - the coloured rows of its web view - and an event
/// sits in one or more of them. An inactive one holds nothing, so it is not offered.
fn active_subcalendars(said: &Value) -> Value {
    json!(
        said.pointer("/configuration/subcalendars")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter(|sub| sub["active"].as_bool() != Some(false))
                    .filter_map(|sub| {
                        Some(json!({
                            "id": sub["id"].as_i64()?,
                            "name": sub["name"].as_str().unwrap_or_default(),
                        }))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    )
}

/// The events between two moments, oldest first.
///
/// Teamup does the filtering and puts every instance of a repeating event on the list, so a wide window
/// costs the same here as a narrow one costs on the server, and the ids of the instances are the ones a
/// caller passes back to change one of them.
pub fn list_events(ctx: &Ctx) -> Result<Out, String> {
    let calendar = calendar(ctx)?;
    let from = time(ctx, "from")?.instant().date().iso();
    let to = time(ctx, "to")?.instant().date().iso();
    if to < from {
        return Err("`to` is before `from`".to_owned());
    }
    let (zone, _) = tz::here(Stamp::now());

    let said = config::with_teamup(|teamup| teamup.events(&calendar, &from, &to, &zone))?;
    let mut events: Vec<Value> = said
        .get("events")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(event_json)
        .collect();
    // The wall clocks all name this machine's zone, so their instants are what sorts them; summer time
    // can put two events in one window an hour apart on the clock but not in time.
    events.sort_by_key(|event| {
        event["start"]
            .as_str()
            .and_then(|text| tz::parse(text).ok())
            .map(|when| when.instant().unix())
    });

    Ok(json!({ "events": events, "count": events.len() }).into())
}

/// One event as a tool reports it, in this machine's wall clock.
///
/// A whole-day event arrives with a `00:00:00` start and a `23:59:00` end, which are not what a person
/// means by "the 21st"; the form of the value says it is a whole day, so it is reported as the two bare
/// dates. `readonly` is passed on because Teamup sets it for an event in a sub-calendar this key may
/// not change, and a caller that knows is spared a failed write.
fn event_json(event: &Value) -> Value {
    let text = |key: &str| event.get(key).and_then(Value::as_str).unwrap_or_default();
    let all_day = event["all_day"].as_bool() == Some(true);
    let shown = |text: &str| {
        if all_day {
            tz::parse(text).map_or_else(|_| text.to_owned(), |when| when.date().iso())
        } else {
            teamup_time(text)
        }
    };
    let mut out = json!({
        "uid": text("id"),
        "summary": text("title"),
        "start": shown(text("start_dt")),
        "end": shown(text("end_dt")),
    });
    if all_day {
        out["all_day"] = json!(true);
    }
    if event["readonly"].as_bool() == Some(true) {
        out["readonly"] = json!(true);
    }
    for (key, from) in [
        ("description", "notes"),
        ("location", "location"),
        ("who", "who"),
        ("repeats", "rrule"),
    ] {
        if !text(from).is_empty() {
            out[key] = json!(text(from));
        }
    }
    if let Some(ids) = event.get("subcalendar_ids").and_then(Value::as_array)
        && !ids.is_empty()
    {
        out["subcalendars"] = json!(ids);
    }
    out
}

/// A time from Teamup, rewritten as the local wall clock with its offset.
///
/// A whole-day event arrives as a bare date and stays one. A value we cannot read is passed through
/// rather than dropped: a time in a shape we did not expect is still worth showing.
fn teamup_time(text: &str) -> String {
    tz::parse(text).map_or_else(|_| text.to_owned(), tz::format)
}

/// What a time argument becomes on the way to Teamup, and whether it is a whole day.
///
/// A bare date is a whole day, and the form of the value is the whole of how that is said: there is no
/// `all_day` flag for a caller to keep in step with. Teamup writes a whole day as midnight to the last
/// minute of its last day, so `start` is `00:00:00` and `end` is `23:59:00`, which is the shape its own
/// answers come back in. `end` is the last day, included; the iCalendar habit of ending on the day
/// after belongs to `mcps/caldav`.
fn written_when(text: &str, role: Role) -> Result<(Value, bool), String> {
    Ok(match tz::parse(text)? {
        When::Day(date) => {
            let day = date.iso();
            let time = match role {
                Role::Start => "00:00:00",
                Role::End => "23:59:00",
            };
            (json!(format!("{day}T{time}")), true)
        }
        When::At(instant) => (json!(tz::format(instant)), false),
    })
}

/// Which end of an event a time argument is, so a whole day gets midnight or the last minute.
#[derive(Clone, Copy)]
enum Role {
    Start,
    End,
}

/// Two times that must agree about being a whole day, as `(start, end, all_day)` or a refusal.
fn agreed_when(
    start: Option<&str>,
    end: Option<&str>,
) -> Result<(Option<Value>, Option<Value>, Option<bool>), String> {
    if start.is_none() && end.is_none() {
        return Ok((None, None, None));
    }
    let read =
        |given: Option<&str>, role: Role, what: &str| -> Result<Option<(Value, bool)>, String> {
            given
                .map(|text| written_when(text, role))
                .transpose()
                .map_err(|e| format!("`{what}`: {e}"))
        };
    let (start, start_day) = match read(start, Role::Start, "start")? {
        Some((value, whole)) => (Some(value), Some(whole)),
        None => (None, None),
    };
    let (end, end_day) = match read(end, Role::End, "end")? {
        Some((value, whole)) => (Some(value), Some(whole)),
        None => (None, None),
    };
    // One of the two given as a bare date and the other as a time cannot both be right, so it is
    // refused before anything is read from Teamup.
    if let (Some(start_day), Some(end_day)) = (start_day, end_day)
        && start_day != end_day
    {
        return Err(
            "`start` and `end` must both be days or both be times; a whole-day event starts and ends \
             on a day."
                .to_owned(),
        );
    }
    let all_day = start_day.or(end_day);
    Ok((start, end, all_day))
}

/// Pick the sub-calendar an event sits in: the one named, or the first there is.
///
/// Teamup requires a sub-calendar id on every event, but a calendar usually has one or two, so making a
/// caller name it every time would be a question with one answer. A name that matches none is refused
/// by name, with the ones there are.
fn subcalendar_ids(
    teamup: &mut Teamup,
    calendar: &str,
    wanted: Option<&str>,
) -> Result<Vec<i64>, String> {
    let said = teamup.configuration(calendar)?;
    let all: Vec<(i64, String)> = active_subcalendars(&said)
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|sub| Some((sub["id"].as_i64()?, sub["name"].as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let one = all
        .first()
        .ok_or("this calendar has no sub-calendar to put an event in")?;

    Ok(match wanted {
        None => vec![one.0],
        // A number is an id, anything else a name. A caller copies both straight out of
        // `list_calendars`, which shows the two beside each other.
        Some(wanted) => match wanted.parse::<i64>() {
            Ok(id) => {
                if all.iter().any(|(known, _)| *known == id) {
                    vec![id]
                } else {
                    return Err(no_such_subcalendar(wanted, &all));
                }
            }
            Err(_) => {
                let found = all
                    .iter()
                    .find(|(_, name)| name.eq_ignore_ascii_case(wanted))
                    .map(|(id, _)| *id)
                    .ok_or_else(|| no_such_subcalendar(wanted, &all))?;
                vec![found]
            }
        },
    })
}

fn no_such_subcalendar(wanted: &str, all: &[(i64, String)]) -> String {
    format!(
        "this calendar has no sub-calendar `{wanted}`. These are the ones `list_calendars` reports: {}",
        all.iter()
            .map(|(id, name)| format!("{id} {name}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Add an event, and return the `uid` that addresses it afterwards.
pub fn create_event(ctx: &Ctx) -> Result<Out, String> {
    let calendar = calendar(ctx)?;
    let summary = ctx.str("summary")?.to_owned();
    let (start, end, all_day) = agreed_when(Some(ctx.str("start")?), Some(ctx.str("end")?))?;
    let start = start.expect("`start` was read, so it is there");
    let subcalendar = ctx.opt_str("subcalendar");

    let uid = config::with_teamup(|teamup| {
        let subcalendar_ids = subcalendar_ids(teamup, &calendar, subcalendar)?;
        let mut body = json!({
            "subcalendar_ids": subcalendar_ids,
            "title": summary,
            "start_dt": start,
            "end_dt": end.unwrap_or_else(|| start.clone()),
            "all_day": all_day.unwrap_or(false),
        });
        put_text(ctx, &mut body, ["notes", "location", "who"]);
        let said = teamup.create(&calendar, &body)?;
        event_id(&said, "Teamup answered the create without an event id")
    })?;

    Ok(json!({ "uid": uid, "calendar": calendar }).into())
}

/// Change an event. Only the fields given are changed and the rest are left as they are.
///
/// Teamup reads a PUT as the whole event, so the current event is read first and put back with the
/// caller's fields on top. An empty string clears a text field, which is the only way to take one off
/// an event once it is set.
pub fn update_event(ctx: &Ctx) -> Result<Out, String> {
    let calendar = calendar(ctx)?;
    let uid = ctx.str("uid")?.to_owned();
    let (start, end, all_day) = agreed_when(ctx.opt_str("start"), ctx.opt_str("end"))?;

    config::with_teamup(|teamup| {
        let said = teamup.event(&calendar, &uid)?;
        let mut body = said
            .get("event")
            .cloned()
            .ok_or_else(|| format!("Teamup answered the read without an event: {said}"))?;
        body["id"] = json!(uid);
        if let Some(value) = ctx.opt_str("summary") {
            body["title"] = json!(value);
        }
        if let Some(start) = start {
            body["start_dt"] = start;
        }
        if let Some(end) = end {
            body["end_dt"] = end;
        }
        if let Some(all_day) = all_day {
            body["all_day"] = json!(all_day);
        }
        for (key, argument) in [
            ("notes", "description"),
            ("location", "location"),
            ("who", "who"),
        ] {
            if let Some(value) = ctx.opt_str(argument) {
                body[key] = json!(value);
            }
        }
        if let Some(wanted) = ctx.opt_str("subcalendar") {
            body["subcalendar_ids"] = json!(subcalendar_ids(teamup, &calendar, Some(wanted))?);
        }
        teamup.update(&calendar, &uid, &body)?;
        Ok(())
    })?;
    Ok(json!({ "uid": uid, "calendar": calendar }).into())
}

/// Remove an event by the `uid` a listing gave.
pub fn delete_event(ctx: &Ctx) -> Result<Out, String> {
    let calendar = calendar(ctx)?;
    let uid = ctx.str("uid")?.to_owned();
    config::with_teamup(|teamup| teamup.delete(&calendar, &uid))?;
    Ok(format!("event `{uid}` is gone").into())
}

// ---- the admin door --------------------------------------------------------------------------------

/// Store the API key.
pub fn set_api_key(ctx: &Ctx) -> Result<Out, String> {
    config::set_api_key(ctx.str("api_key")?)?;
    mcp::changed(mcp::STATUS);
    Ok(
        "the API key is stored in the keyring. Now add one calendar key per calendar with \
        `add_calendar`."
            .into(),
    )
}

/// Add one calendar key to the list this daemon serves.
pub fn add_calendar(ctx: &Ctx) -> Result<Out, String> {
    let key = config::add_calendar(ctx.str("key")?)?;
    mcp::changed(mcp::STATUS);
    Ok(format!(
        "`{key}` is added. Call `test_connection` to prove it works, or `list_calendars` on the \
         calendar door to read what is in it."
    )
    .into())
}

/// Remove one calendar key from the list. Nothing on Teamup changes.
pub fn remove_calendar(ctx: &Ctx) -> Result<Out, String> {
    let key = config::remove_calendar(ctx.str("key")?)?;
    mcp::changed(mcp::STATUS);
    Ok(
        format!("`{key}` is no longer served by this daemon; the calendar on Teamup is untouched.")
            .into(),
    )
}

/// Ask Teamup for every configured calendar's name. The one call that proves the API key and the
/// calendar keys all work together.
pub fn test_connection(_: &Ctx) -> Result<Out, String> {
    let keys = config::setup()?.calendars;
    if keys.is_empty() {
        return Err(
            "no calendar is set up yet. Add one key per calendar with `add_calendar` first."
                .to_owned(),
        );
    }
    config::with_teamup(|teamup| {
        let found = keys
            .iter()
            .map(|key| {
                let said = teamup.configuration(key)?;
                Ok::<_, String>(json!({
                    "calendar": key,
                    "name": calendar_name(&said, key),
                    "subcalendars": active_subcalendars(&said)
                        .as_array()
                        .map(|list| list.len())
                        .unwrap_or(0),
                }))
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(json!({ "works": true, "calendars": found }).into())
    })
}

/// Change the switches for the tools that change something. The lib announces the changed tool list
/// to the calendar door's connections on its own.
pub fn offer_tools(ctx: &Ctx) -> Result<Out, String> {
    let now = crate::offered::set(ctx.args)?;
    mcp::changed(mcp::STATUS);
    Ok(crate::offered::describe(now).into())
}

/// Forget the keys and the API secret.
pub fn forget(_: &Ctx) -> Result<Out, String> {
    config::forget()?;
    mcp::changed(mcp::STATUS);
    Ok("the calendar keys are gone from the settings and the API key is out of the keyring. Nothing \
        on Teamup changed."
        .into())
}

// ---- small helpers ---------------------------------------------------------------------------------

/// A time argument parsed the way this backend reads every one: a time with no zone is this machine's
/// wall clock, a bare date is a whole day.
fn time(ctx: &Ctx, key: &str) -> Result<When, String> {
    tz::parse(ctx.str(key)?)
}

/// A `notes`, `location`, or `who` argument put in the body when it was given and is not empty.
fn put_text(ctx: &Ctx, body: &mut Value, into: [&'static str; 3]) {
    for key in into {
        let from = match key {
            "notes" => "description",
            "location" => "location",
            "who" => "who",
            _ => unreachable!("these three are the only callers"),
        };
        if let Some(value) = ctx.opt_str(from)
            && !value.is_empty()
        {
            body[key] = json!(value);
        }
    }
}

/// The id of the event a create or update answer names.
fn event_id(said: &Value, missing: &str) -> Result<String, String> {
    said.pointer("/event/id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("{missing}: {said}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A whole-day event is written as two bare dates, and a timed one as two wall clocks with their
    /// offset. The form of the arguments decides, so there is no flag to keep in step with.
    #[test]
    fn the_form_of_the_time_says_whether_the_event_is_a_whole_day() {
        let whole = written_when("2026-10-01", Role::Start).expect("a day");
        assert_eq!(whole, (json!("2026-10-01T00:00:00"), true));
        let last = written_when("2026-10-03", Role::End).expect("a day");
        assert_eq!(last, (json!("2026-10-03T23:59:00"), true));

        let timed = written_when("2026-10-01T14:30:00+02:00", Role::Start).expect("a time");
        assert_eq!(timed.0, json!("2026-10-01T14:30:00+02:00"));
        assert_eq!(timed.1, false);
    }

    /// One of the two times a bare date and the other not cannot both be right. It is refused on its
    /// own terms, before anything is read from Teamup, so the message is about the times.
    #[test]
    fn a_day_and_a_time_in_one_event_are_refused_together() {
        let refused = agreed_when(Some("2026-10-01"), Some("2026-10-01T15:00:00+02:00"))
            .expect_err("a refusal");
        assert!(refused.contains("both be days"), "{refused}");

        let fine = agreed_when(
            Some("2026-10-01T14:30:00+02:00"),
            Some("2026-10-01T15:00:00+02:00"),
        )
        .expect("two times");
        assert_eq!(fine.2, Some(false));
    }
}
