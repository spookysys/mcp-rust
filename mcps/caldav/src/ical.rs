//! iCalendar, RFC 5545: reading the events and tasks a server sends, and writing the ones we create.
//!
//! The format is lines of `NAME;PARAM=VALUE:VALUE`, nested between `BEGIN:` and `END:`. Two details
//! account for most of the code. A long line is folded, so a line beginning with a space continues the
//! one before it and must be joined before anything is read. And a text value escapes its commas,
//! semicolons, backslashes, and newlines, so it must be unescaped after.
//!
//! Only VEVENT and VTODO are read, because those are what this backend serves. Anything else in the
//! calendar - a VTIMEZONE, a VJOURNAL, an alarm - is parsed into the tree and then ignored, never
//! dropped on the floor while parsing, so a calendar full of them still yields its events.
//!
//! A time this file writes is the wall clock here with the zone's name, `DTSTART;TZID=Europe/Berlin:
//! 20260821T143000`, which is how a phone writes one. The reason is a repeating event: written in UTC
//! it moves by an hour when the clocks change, because the rule repeats the UTC time. Written as a
//! wall clock it repeats at 14:30 all year, which is what the person meant. `DTSTAMP` and `COMPLETED`
//! are UTC, because RFC 5545 says they must be. A date is a `DATE`, with no time and no zone. A time
//! this file reads may carry a `TZID`, or nothing at all; [`net::tz`] resolves both against the
//! machine's zone files. What a *tool* reports is a different question, and the answer is a local wall
//! clock with its offset - see `AGENTS.md`.

use net::Stamp;
use net::date::{When, parse_ical};

use net::tz;

/// One property line: `DTSTART;TZID=Europe/Berlin:20260821T143000`.
#[derive(Debug, Clone)]
pub struct Prop {
    pub name: String,
    pub params: Vec<(String, String)>,
    pub value: String,
}

impl Prop {
    fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// A `BEGIN:`/`END:` block and everything in it.
#[derive(Debug, Clone, Default)]
pub struct Component {
    pub name: String,
    pub props: Vec<Prop>,
    pub children: Vec<Component>,
}

impl Component {
    /// Every child block of one kind, at the top level of this one.
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Component> {
        self.children.iter().filter(move |child| child.name == name)
    }

    fn prop(&self, name: &str) -> Option<&Prop> {
        self.props.iter().find(|prop| prop.name == name)
    }

    /// A property's value, unescaped, or `None` when it is absent or empty.
    fn text(&self, name: &str) -> Option<String> {
        self.prop(name)
            .map(|prop| unescape(&prop.value))
            .filter(|value| !value.is_empty())
    }

    /// A property read as a day or an instant.
    fn time(&self, name: &str) -> Option<When> {
        let prop = self.prop(name)?;
        let wall = match parse_ical(&prop.value).ok()? {
            // A date has no zone by definition.
            day @ When::Day(_) => return Some(day),
            When::At(wall) => wall,
        };
        // A value ending in Z is already UTC.
        if prop.value.trim().ends_with(['Z', 'z']) {
            return Some(When::At(wall));
        }
        Some(When::At(match prop.param("TZID") {
            // A zone this machine does not have leaves the wall clock as written. That is wrong by the
            // offset, and it is closer to the sender's meaning than refusing to report the event.
            Some(zone) => tz::to_utc(zone, wall).unwrap_or(wall),
            // No zone and no Z is a floating time, which RFC 5545 says is local wherever it is read.
            // Here that is this machine, the same zone a tool argument with no zone is read in.
            None => tz::here_to_utc(wall),
        }))
    }
}

/// An appointment.
#[derive(Debug, Clone)]
pub struct Event {
    pub uid: String,
    pub summary: String,
    pub description: Option<String>,
    pub location: Option<String>,
    pub status: Option<String>,
    /// A day for a whole-day event, an instant otherwise. `end` is the same kind as `start`.
    pub start: When,
    /// Exclusive, as iCalendar defines it: a whole-day event on the 21st ends on the 22nd.
    pub end: When,
    /// The `RRULE` line as the server wrote it, passed through rather than taken apart. A caller that
    /// wants to change the recurrence sends a new one.
    pub rrule: Option<String>,
}

/// A task.
#[derive(Debug, Clone)]
pub struct Todo {
    pub uid: String,
    pub summary: String,
    pub description: Option<String>,
    pub location: Option<String>,
    /// `NEEDS-ACTION`, `IN-PROCESS`, `COMPLETED`, or `CANCELLED`. RFC 5545 says a task without one is
    /// `NEEDS-ACTION`, and this fills that in so no reader has to remember.
    pub status: String,
    pub due: Option<When>,
    pub start: Option<When>,
    pub completed: Option<Stamp>,
    /// `X-APPLE-SORT-ORDER`, which is where a task list keeps the order somebody dragged things into.
    pub sort_order: Option<i64>,
}

/// The four task states RFC 5545 defines, and the default for a task that names none.
pub const TODO_STATUSES: &[&str] = &["NEEDS-ACTION", "IN-PROCESS", "COMPLETED", "CANCELLED"];
pub const NEEDS_ACTION: &str = "NEEDS-ACTION";

/// Read a calendar into its components.
pub fn parse(text: &str) -> Result<Component, String> {
    let mut stack: Vec<Component> = Vec::new();
    let mut done: Option<Component> = None;

    for line in unfold(text) {
        let prop = property(&line)?;
        match prop.name.as_str() {
            "BEGIN" => stack.push(Component {
                name: prop.value.trim().to_ascii_uppercase(),
                ..Component::default()
            }),
            "END" => {
                let block = stack
                    .pop()
                    .ok_or_else(|| format!("END:{} closes nothing", prop.value))?;
                let closing = prop.value.trim().to_ascii_uppercase();
                if block.name != closing {
                    return Err(format!("BEGIN:{} is closed by END:{closing}", block.name));
                }
                match stack.last_mut() {
                    Some(parent) => parent.children.push(block),
                    None => done = Some(block),
                }
            }
            _ => {
                if let Some(block) = stack.last_mut() {
                    block.props.push(prop);
                }
            }
        }
    }

    if let Some(unclosed) = stack.last() {
        return Err(format!("BEGIN:{} is never closed", unclosed.name));
    }
    done.ok_or_else(|| "this is not an iCalendar object: no BEGIN:VCALENDAR".to_owned())
}

/// Every event at the top level of a calendar.
pub fn events(calendar: &Component) -> Vec<Event> {
    calendar
        .all("VEVENT")
        .filter_map(|block| {
            let uid = block.text("UID")?;
            let start = block.time("DTSTART")?;
            // No DTEND means a zero-length event, except for a whole-day one, which RFC 5545 says
            // lasts the day. DURATION is the other way to say the same thing, and is ignored here
            // because nothing this backend writes uses it and reading it wrong is worse than not.
            let end = block.time("DTEND").unwrap_or(match start {
                When::Day(day) => When::Day(day.plus_days(1)),
                at => at,
            });
            Some(Event {
                uid,
                summary: block.text("SUMMARY").unwrap_or_default(),
                description: block.text("DESCRIPTION"),
                location: block.text("LOCATION"),
                status: block.text("STATUS"),
                start,
                end,
                rrule: block.prop("RRULE").map(|prop| prop.value.clone()),
            })
        })
        .collect()
}

/// Every task in a calendar.
pub fn todos(calendar: &Component) -> Vec<Todo> {
    calendar
        .all("VTODO")
        .filter_map(|block| {
            Some(Todo {
                uid: block.text("UID")?,
                summary: block.text("SUMMARY").unwrap_or_default(),
                description: block.text("DESCRIPTION"),
                location: block.text("LOCATION"),
                status: block
                    .text("STATUS")
                    .map(|s| s.to_ascii_uppercase())
                    .unwrap_or_else(|| NEEDS_ACTION.to_owned()),
                due: block.time("DUE"),
                start: block.time("DTSTART"),
                completed: block.time("COMPLETED").map(When::instant),
                sort_order: block
                    .text("X-APPLE-SORT-ORDER")
                    .and_then(|v| v.parse().ok()),
            })
        })
        .collect()
}

/// The product identifier this backend stamps on everything it writes.
const PRODID: &str = "-//mcp-rust//caldav//EN";

/// One date or time property, as this backend writes it: a day as a `DATE`, an instant as the wall
/// clock here with the zone's name. With no zone files the instant is written in UTC, which is the
/// one form that needs no zone.
///
/// No `VTIMEZONE` goes with the name. RFC 5545 asks for one, and every server and client met so far
/// reads an IANA name without it, the same way they read the `TZID` a phone writes.
fn time_line(name: &str, when: When) -> String {
    match when {
        When::Day(date) => format!("{name};VALUE=DATE:{}", date.ical()),
        When::At(instant) => match tz::here(instant) {
            (zone, _) if zone == "UTC" => format!("{name}:{}", instant.ical()),
            (zone, offset) => format!("{name};TZID={zone}:{}", instant.ical_at(offset)),
        },
    }
}

/// Write an event as a whole calendar object, ready to PUT.
pub fn build_event(event: &Event) -> String {
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        format!("PRODID:{PRODID}"),
        "BEGIN:VEVENT".to_owned(),
        format!("UID:{}", escape(&event.uid)),
        format!("DTSTAMP:{}", Stamp::now().ical()),
    ];
    lines.push(time_line("DTSTART", event.start));
    lines.push(time_line("DTEND", event.end));
    lines.push(format!("SUMMARY:{}", escape(&event.summary)));
    if let Some(description) = &event.description {
        lines.push(format!("DESCRIPTION:{}", escape(description)));
    }
    if let Some(location) = &event.location {
        lines.push(format!("LOCATION:{}", escape(location)));
    }
    if let Some(status) = &event.status {
        lines.push(format!("STATUS:{status}"));
    }
    if let Some(rrule) = &event.rrule {
        lines.push(format!("RRULE:{rrule}"));
    }
    lines.push("END:VEVENT".to_owned());
    lines.push("END:VCALENDAR".to_owned());
    fold(&lines)
}

/// Write a task as a whole calendar object, ready to PUT.
pub fn build_todo(todo: &Todo) -> String {
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        format!("PRODID:{PRODID}"),
        "BEGIN:VTODO".to_owned(),
        format!("UID:{}", escape(&todo.uid)),
        format!("DTSTAMP:{}", Stamp::now().ical()),
        format!("SUMMARY:{}", escape(&todo.summary)),
        format!("STATUS:{}", todo.status),
    ];
    if let Some(due) = todo.due {
        lines.push(time_line("DUE", due));
    }
    if let Some(start) = todo.start {
        lines.push(time_line("DTSTART", start));
    }
    if let Some(completed) = todo.completed {
        lines.push(format!("COMPLETED:{}", completed.ical()));
        // RFC 5545 pairs a completion time with a percentage, and a task list that shows a progress
        // bar reads the percentage rather than the status.
        lines.push("PERCENT-COMPLETE:100".to_owned());
    }
    if let Some(description) = &todo.description {
        lines.push(format!("DESCRIPTION:{}", escape(description)));
    }
    if let Some(location) = &todo.location {
        lines.push(format!("LOCATION:{}", escape(location)));
    }
    if let Some(order) = todo.sort_order {
        lines.push(format!("X-APPLE-SORT-ORDER:{order}"));
    }
    lines.push("END:VTODO".to_owned());
    lines.push("END:VCALENDAR".to_owned());
    fold(&lines)
}

/// Join folded lines back into whole ones.
///
/// A continuation is a line beginning with a space or a tab, and the one leading character comes off.
/// CRLF is what the standard says; a bare LF arrives often enough that both are accepted.
fn unfold(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        match line.strip_prefix([' ', '\t']) {
            Some(rest) => {
                if let Some(previous) = lines.last_mut() {
                    previous.push_str(rest);
                }
            }
            None if line.is_empty() => {}
            None => lines.push(line.to_owned()),
        }
    }
    lines
}

/// Split one line into its name, its parameters, and its value.
fn property(line: &str) -> Result<Prop, String> {
    // A colon inside a quoted parameter is not the one that ends the name and parameters, so the scan
    // tracks the quotes rather than taking the first colon.
    let mut quoted = false;
    let mut colon = None;
    for (at, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ':' if !quoted => {
                colon = Some(at);
                break;
            }
            _ => {}
        }
    }
    let colon = colon.ok_or_else(|| format!("`{line}` is not an iCalendar property: no colon"))?;
    let (head, value) = line.split_at(colon);
    let value = value[1..].to_owned();

    let mut parts = split_params(head);
    let name = parts.next().unwrap_or_default().trim().to_ascii_uppercase();
    if name.is_empty() {
        return Err(format!("`{line}` is not an iCalendar property: no name"));
    }

    let params = parts
        .filter_map(|part| {
            let (key, value) = part.split_once('=')?;
            Some((
                key.trim().to_ascii_uppercase(),
                value.trim().trim_matches('"').to_owned(),
            ))
        })
        .collect();

    Ok(Prop {
        name,
        params,
        value,
    })
}

/// Split on the semicolons that separate parameters, ignoring any inside quotes.
fn split_params(head: &str) -> impl Iterator<Item = &str> {
    let mut parts = Vec::new();
    let mut quoted = false;
    let mut from = 0;
    for (at, c) in head.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ';' if !quoted => {
                parts.push(&head[from..at]);
                from = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&head[from..]);
    parts.into_iter()
}

/// Undo the escaping a TEXT value carries.
fn unescape(value: &str) -> String {
    if !value.contains('\\') {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some('\\') => out.push('\\'),
            Some(',') => out.push(','),
            Some(';') => out.push(';'),
            // A backslash before anything else was not an escape. Keep both characters: dropping the
            // backslash would quietly change a Windows path somebody put in a description.
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Escape a TEXT value for writing.
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            // A bare carriage return would end the line early and truncate everything after it.
            '\r' => {}
            _ => out.push(c),
        }
    }
    out
}

/// Join lines with CRLF, folding any that runs past 75 octets.
///
/// The fold never splits a character: a continuation begins at a character boundary, so a summary in
/// Greek or an emoji in a description survives the trip.
fn fold(lines: &[String]) -> String {
    const WIDTH: usize = 75;
    let mut out = String::new();
    for line in lines {
        let mut rest = line.as_str();
        let mut first = true;
        loop {
            // A continuation line spends one octet on its leading space.
            let room = if first { WIDTH } else { WIDTH - 1 };
            if rest.len() <= room {
                if !first {
                    out.push(' ');
                }
                out.push_str(rest);
                out.push_str("\r\n");
                break;
            }
            let mut cut = room;
            while cut > 0 && !rest.is_char_boundary(cut) {
                cut -= 1;
            }
            if !first {
                out.push(' ');
            }
            out.push_str(&rest[..cut]);
            out.push_str("\r\n");
            rest = &rest[cut..];
            first = false;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use net::date::{Date, parse_iso};

    /// A day or an instant, as a tool argument is read.
    fn at(text: &str) -> When {
        parse_iso(text).expect(text)
    }

    /// The instant inside a `When`, for a test that knows it read a time.
    fn instant(when: When) -> Stamp {
        match when {
            When::At(instant) => instant,
            When::Day(day) => panic!("{} is a day, not a time", day.iso()),
        }
    }

    const FROM_A_PHONE: &str = "BEGIN:VCALENDAR\r\n\
        VERSION:2.0\r\n\
        PRODID:-//Apple Inc.//iPhone//EN\r\n\
        BEGIN:VTIMEZONE\r\n\
        TZID:Europe/Berlin\r\n\
        END:VTIMEZONE\r\n\
        BEGIN:VEVENT\r\n\
        UID:abc-123\r\n\
        DTSTART;TZID=Europe/Berlin:20260821T143000\r\n\
        DTEND;TZID=Europe/Berlin:20260821T153000\r\n\
        SUMMARY:Lunch with Ann\\, then a walk\r\n\
        DESCRIPTION:Bring the\r\n  long report\\nand a pen\r\n\
        LOCATION:Kantine\r\n\
        RRULE:FREQ=WEEKLY;BYDAY=FR\r\n\
        END:VEVENT\r\n\
        END:VCALENDAR\r\n";

    #[test]
    fn an_event_from_a_phone_reads_with_the_right_instant_and_text() {
        let calendar = parse(FROM_A_PHONE).expect("a calendar");
        let events = events(&calendar);
        assert_eq!(events.len(), 1, "one event, and the VTIMEZONE is not one");

        let event = &events[0];
        assert_eq!(event.uid, "abc-123");
        // Berlin in August is two hours ahead, so 14:30 there is 12:30 UTC.
        assert_eq!(instant(event.start).iso(), "2026-08-21T12:30:00Z");
        assert_eq!(instant(event.end).iso(), "2026-08-21T13:30:00Z");
        assert_eq!(event.summary, "Lunch with Ann, then a walk");
        // The folded line is joined, and the escaped newline becomes one.
        assert_eq!(
            event.description.as_deref(),
            Some("Bring the long report\nand a pen")
        );
        assert_eq!(event.rrule.as_deref(), Some("FREQ=WEEKLY;BYDAY=FR"));
    }

    #[test]
    fn a_whole_day_event_ends_the_next_day_even_with_no_dtend() {
        let calendar = parse(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\nDTSTART;VALUE=DATE:20260821\r\n\
             SUMMARY:Holiday\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        )
        .expect("a calendar");
        let event = &events(&calendar)[0];
        let day = |year, month, day| When::Day(Date { year, month, day });
        assert_eq!(event.start, day(2026, 8, 21));
        assert_eq!(event.end, day(2026, 8, 22));
    }

    /// A whole-day event is written as a DATE, the same day it was given, whatever zone this machine
    /// is in. This is the test for the day-early bug: a day never passes through a midnight.
    #[test]
    fn a_whole_day_event_is_written_as_the_day_it_was_given() {
        let event = Event {
            uid: "day".to_owned(),
            summary: "Holiday".to_owned(),
            description: None,
            location: None,
            status: None,
            start: at("2026-08-21"),
            end: at("2026-08-22"),
            rrule: None,
        };
        let written = build_event(&event);
        assert!(
            written.contains("DTSTART;VALUE=DATE:20260821\r\n"),
            "{written}"
        );
        assert!(
            written.contains("DTEND;VALUE=DATE:20260822\r\n"),
            "{written}"
        );
        let again = &events(&parse(&written).expect("what we wrote"))[0];
        assert_eq!(again.start, event.start);
        assert_eq!(again.end, event.end);
    }

    /// A timed event is written as the wall clock here with the zone's name, the way a phone writes
    /// it, so a repeating event keeps its wall-clock time when the clocks change.
    #[test]
    fn a_timed_event_is_written_as_a_wall_clock_with_its_zone() {
        if tz::local_zone().as_deref() != Some("Europe/Berlin") {
            return;
        }
        let event = Event {
            uid: "timed".to_owned(),
            summary: "Standup".to_owned(),
            description: None,
            location: None,
            status: None,
            start: at("2026-08-21T12:30:00Z"),
            end: at("2026-08-21T13:00:00Z"),
            rrule: Some("FREQ=WEEKLY;BYDAY=FR".to_owned()),
        };
        let written = build_event(&event);
        assert!(
            written.contains("DTSTART;TZID=Europe/Berlin:20260821T143000\r\n"),
            "{written}"
        );
        let again = &events(&parse(&written).expect("what we wrote"))[0];
        assert_eq!(again.start, event.start);
    }

    #[test]
    fn a_task_with_no_status_needs_action() {
        let calendar = parse(
            "BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nUID:t1\r\nSUMMARY:Pay the bill\r\n\
             DUE:20260901T090000Z\r\nX-APPLE-SORT-ORDER:7\r\nEND:VTODO\r\nEND:VCALENDAR\r\n",
        )
        .expect("a calendar");
        let todo = &todos(&calendar)[0];
        assert_eq!(todo.status, NEEDS_ACTION);
        assert_eq!(
            instant(todo.due.expect("a due date")).iso(),
            "2026-09-01T09:00:00Z"
        );
        assert_eq!(todo.sort_order, Some(7));
    }

    /// What is written reads back as what went in, which is the only test that covers both directions
    /// at once.
    #[test]
    fn an_event_survives_being_written_and_read_again() {
        let original = Event {
            uid: "round-trip".to_owned(),
            summary: "Semi; colon, comma \\ slash".to_owned(),
            description: Some("line one\nline two, with a comma".to_owned()),
            location: Some("Zimmer 3".to_owned()),
            status: Some("CONFIRMED".to_owned()),
            start: at("2026-08-21T12:30:00Z"),
            end: at("2026-08-21T13:30:00Z"),
            rrule: Some("FREQ=DAILY;COUNT=3".to_owned()),
        };
        let again = &events(&parse(&build_event(&original)).expect("what we wrote"))[0];

        assert_eq!(again.uid, original.uid);
        assert_eq!(again.summary, original.summary);
        assert_eq!(again.description, original.description);
        assert_eq!(again.location, original.location);
        assert_eq!(again.status, original.status);
        assert_eq!(again.start, original.start);
        assert_eq!(again.end, original.end);
        assert_eq!(again.rrule, original.rrule);
    }

    #[test]
    fn a_task_survives_being_written_and_read_again() {
        let original = Todo {
            uid: "t-round".to_owned(),
            summary: "Ring the Finanzamt".to_owned(),
            description: None,
            location: None,
            status: "COMPLETED".to_owned(),
            due: Some(at("2026-09-01T09:00:00Z")),
            start: None,
            completed: Some(instant(at("2026-08-30T17:04:00Z"))),
            sort_order: Some(3),
        };
        let again = &todos(&parse(&build_todo(&original)).expect("what we wrote"))[0];

        assert_eq!(again.status, "COMPLETED");
        assert_eq!(again.due, original.due);
        assert_eq!(again.completed, original.completed);
        assert_eq!(again.sort_order, Some(3));
    }

    /// A long summary is folded on write and joined on read, and a multi-byte character is never cut
    /// in half by the fold.
    #[test]
    fn a_long_line_folds_without_splitting_a_character() {
        let long = "Тренировка ".repeat(20);
        let event = Event {
            uid: "long".to_owned(),
            summary: long.trim_end().to_owned(),
            description: None,
            location: None,
            status: None,
            start: at("2026-08-21T12:00:00Z"),
            end: at("2026-08-21T13:00:00Z"),
            rrule: None,
        };
        let written = build_event(&event);
        assert!(
            written
                .lines()
                .all(|line| line.trim_end_matches('\r').len() <= 75),
            "a line ran past 75 octets"
        );
        assert_eq!(
            events(&parse(&written).expect("valid"))
                .swap_remove(0)
                .summary,
            event.summary
        );
    }

    /// A colon inside a quoted parameter does not end the parameters.
    #[test]
    fn a_quoted_parameter_may_hold_a_colon() {
        let prop = property("ATTENDEE;CN=\"Ann: the boss\";ROLE=CHAIR:mailto:ann@example.org")
            .expect("a property");
        assert_eq!(prop.name, "ATTENDEE");
        assert_eq!(prop.param("CN"), Some("Ann: the boss"));
        assert_eq!(prop.param("ROLE"), Some("CHAIR"));
        assert_eq!(prop.value, "mailto:ann@example.org");
    }

    /// A backslash that escapes nothing keeps both characters, so a path in a description survives.
    #[test]
    fn a_backslash_before_an_ordinary_character_is_kept() {
        assert_eq!(unescape("C:\\\\Users\\x"), "C:\\Users\\x");
    }

    #[test]
    fn something_that_is_not_a_calendar_is_an_error() {
        assert!(parse("<html>Not found</html>").is_err());
        assert!(
            parse("BEGIN:VCALENDAR\r\n")
                .unwrap_err()
                .contains("never closed")
        );
        assert!(
            parse("BEGIN:VEVENT\r\nEND:VTODO\r\n")
                .unwrap_err()
                .contains("closed by")
        );
    }

    /// A calendar this backend cannot fully understand still yields the events it can.
    #[test]
    fn an_unreadable_event_does_not_lose_the_readable_ones() {
        let calendar = parse(
            "BEGIN:VCALENDAR\r\n\
             BEGIN:VEVENT\r\nSUMMARY:no uid, so not addressable\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:good\r\nDTSTART:20260821T120000Z\r\nSUMMARY:fine\r\nEND:VEVENT\r\n\
             END:VCALENDAR\r\n",
        )
        .expect("a calendar");
        let events = events(&calendar);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].uid, "good");
    }
}
