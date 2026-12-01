//! Calendars and tasks on a CalDAV server.
//!
//! Nothing is kept here. Every read is a request to the server, and every write goes straight to it, so
//! what a tool reports is what is on the server at that moment and an appointment added on a phone a
//! second ago needs no sync to appear. The cost is that every calendar tool needs the network and none
//! of them answers while the server is unreachable. That is the trade we chose: a calendar is small,
//! it is edited from several devices, and a stale copy of one is worse than no copy.
//!
//! Two doors. The bare `mcp-caldav.sock` serves the calendar: reading, adding, changing, and removing
//! events and tasks. `mcp-caldav-admin.sock` serves the account: which server, which user, the
//! password, and a connection test. That is the door the Cockpit page opens. An agent given the bare
//! door cannot change which server this daemon talks to, and cannot read the password back, because
//! nothing anywhere returns it.
//!
//! ```text
//! agent  --> ncat -U             --> mcp-caldav.sock       --> the calendar
//! person --> the Cockpit page    --> mcp-caldav-admin.sock --> the account
//! ```

mod config;
mod dav;
mod ical;
mod offered;
mod prompts;
mod tools;
mod xml;

use mcp::{Arg, Door, Hints, Mcp, Prompt, Tool, Value, json};

/// The `calendar` argument every calendar tool takes: which collection to work in.
fn calendar_arg() -> Value {
    json!({
        "type": "string",
        "description": "The calendar's URL, exactly as `list_calendars` returned it.",
    })
}

/// The `uid` argument the tools that address one object take.
fn uid_arg(what: &str) -> Value {
    json!({
        "type": "string",
        "description": format!("The {what}'s `uid`, from the tool that listed it."),
    })
}

/// The recurrence an event may repeat on, as parts rather than as an `RRULE` string. A caller that has
/// to write `FREQ=WEEKLY;BYDAY=FR` gets it wrong; a caller filling in fields does not.
fn repeats_arg() -> Value {
    json!({
        "type": "object",
        "description": "How the event repeats. Leave it out for an event that happens once.",
        "properties": {
            "freq": {
                "type": "string",
                "enum": ["DAILY", "WEEKLY", "MONTHLY", "YEARLY"],
                "description": "How often. Required when `repeats` is given.",
            },
            "interval": { "type": "integer", "description": "Every N of those. 2 with WEEKLY is every other week." },
            "count": { "type": "integer", "description": "Stop after this many. Cannot be used with `until`." },
            "until": { "type": "string", "description": "Stop after this day, as 2026-12-31, which is included. Cannot be used with `count`." },
            "byday": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Which days: MO TU WE TH FR SA SU. `2FR` is the second Friday of the month.",
            },
            "bymonthday": { "type": "array", "items": { "type": "integer" }, "description": "Which days of the month, 1 to 31." },
            "bymonth": { "type": "array", "items": { "type": "integer" }, "description": "Which months, 1 to 12." },
        },
        "required": ["freq"],
    })
}

/// The rule a tool that changes a calendar carries, as the last paragraph of its description.
///
/// It goes with the tool because a client puts the description in front of the model on every
/// `tools/list`. The model meets the rule at each listing, so a long conversation cannot drift away
/// from it. The calendar door says it again in its instructions. On the calendar door, both appear
/// only while the tool's switch is `soft` or `enforced`.
///
/// One yes. Nothing here reaches another person: this backend writes VEVENTs and VTODOs to the
/// person's own server, it handles no ATTENDEE, and it speaks no scheduling, so no invitation is
/// ever dispatched.
const ASK_FIRST: &str = "Do not call this until the person has said yes to this exact action. Tell \
    them what it changes and how much of it, then wait for a clear yes. \"ok\" or no objection is \
    not a yes. If they say no, do not rephrase it and ask again.";

/// One switch of `offer_tools`: a position, with the person-facing name of each beside its value.
fn switch_arg(order: u32, description: &str) -> Value {
    json!({
        "type": "string",
        "description": description,
        "order": order,
        "oneOf": [
            { "const": "hidden", "title": "Disabled" },
            { "const": "free", "title": "Enabled, no consent" },
            { "const": "soft", "title": "Enabled, soft consent" },
            { "const": "enforced", "title": "Enabled, enforced consent" },
        ],
    })
}

/// The appointments half, which this backend always serves.
const EVENT_TOOLS: &[Tool] = &[
    Tool::new(
        "list_calendars",
        "Every calendar in the account, with the URL each other tool needs. Start here: no other \
         calendar tool can be called without a calendar URL from this one.",
        || json!({ "type": "object", "additionalProperties": false }),
        tools::list_calendars,
    )
    .titled("List the calendars")
    .returning(tools::list_calendars_out)
    .doing(Hints::READS.networked()),
    Tool::new(
        "list_events",
        "The appointments between two moments, oldest first. The server does the filtering, so a wide \
         window costs the same here as a narrow one costs on the server. Times come back as the local \
         wall clock with its offset.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "calendar": calendar_arg(),
                    "from": { "type": "string", "description": "Start of the window, such as 2026-08-21T00:00 for local midnight, or with a Z for UTC." },
                    "to": { "type": "string", "description": "End of the window, written the same way." },
                },
                "required": ["calendar", "from", "to"],
            })
        },
        tools::list_events,
    )
    .titled("List appointments")
    .doing(Hints::READS.networked()),
    Tool::new(
        "create_event",
        "Add an appointment, and return the `uid` that addresses it afterwards. For a whole-day \
         event give `start` and `end` as bare dates, with `end` the day after the last one, \
         which is how iCalendar counts.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "calendar": calendar_arg(),
                    "summary": { "type": "string", "description": "What it is called." },
                    "start": { "type": "string", "description": "When it starts, as 2026-08-21T14:30. A time with no zone is read as local; add a Z or an offset to say otherwise. A bare date, as 2026-08-21, makes a whole-day event." },
                    "end": { "type": "string", "description": "When it ends, in the same form as `start`. For a whole-day event, the day AFTER the last one: a one-day event on the 21st ends on the 22nd." },
                    "description": { "type": "string" },
                    "location": { "type": "string" },
                    "repeats": repeats_arg(),
                },
                "required": ["calendar", "summary", "start", "end"],
            })
        },
        tools::create_event,
    )
    .consenting(ASK_FIRST)
    .titled("Add an appointment")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "update_event",
        "Change an appointment. Only the fields given are changed and the rest are left as they \
         are. Passing empty text for `description` or `location` clears it. Refused if somebody \
         else changed the event since it was read.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "calendar": calendar_arg(),
                    "uid": uid_arg("event"),
                    "summary": { "type": "string" },
                    "start": { "type": "string", "description": "A time with no zone is read as local. A bare date, as 2026-08-21, makes it a whole-day event; then give `end` as a bare date too." },
                    "end": { "type": "string", "description": "In the same form as `start`. For a whole-day event, the day AFTER the last one: a one-day event on the 21st ends on the 22nd." },
                    "description": { "type": "string", "description": "Empty text clears it." },
                    "location": { "type": "string", "description": "Empty text clears it." },
                    "repeats": repeats_arg(),
                },
                "required": ["calendar", "uid"],
            })
        },
        tools::update_event,
    )
    .consenting(ASK_FIRST)
    .titled("Change an appointment")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "delete_event",
        "Remove an appointment. It does not go to a bin; the server has it or it does not.",
        || {
            json!({
                "type": "object",
                "properties": { "calendar": calendar_arg(), "uid": uid_arg("event") },
                "required": ["calendar", "uid"],
            })
        },
        tools::delete_event,
    )
    .consenting(ASK_FIRST)
    .titled("Remove an appointment")
    .doing(Hints::DESTROYS.networked()),
];

/// The tasks half, which a person who keeps their tasks elsewhere can switch off.
const TASK_TOOLS: &[Tool] = &[
    Tool::new(
        "list_todos",
        "The tasks in a calendar. By default the open ones, in the order a task list shows them: what \
         somebody dragged into place first, then what is due soonest.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "calendar": calendar_arg(),
                    "status": {
                        "type": "string",
                        "enum": ["OPEN", "ALL", "NEEDS-ACTION", "IN-PROCESS", "COMPLETED", "CANCELLED"],
                        "description": "OPEN, the default, is NEEDS-ACTION and IN-PROCESS together.",
                    },
                    "due_after": { "type": "string", "description": "Only tasks due at or after this, ISO 8601. Undated tasks are left out when either bound is given." },
                    "due_before": { "type": "string", "description": "Only tasks due at or before this, ISO 8601." },
                    "limit": { "type": "integer", "description": "How many to return. Default 50, most 500." },
                    "offset": { "type": "integer", "description": "How many to skip, for reading a long list in pages." },
                },
                "required": ["calendar"],
            })
        },
        tools::list_todos,
    )
    .titled("List tasks")
    .doing(Hints::READS.networked()),
    Tool::new(
        "create_todo",
        "Add a task. Only `summary` is needed: a task may have no dates at all. `due` is the \
         deadline and `start` is when work on it should begin.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "calendar": calendar_arg(),
                    "summary": { "type": "string", "description": "What the task is." },
                    "due": { "type": "string", "description": "The deadline: a day, as 2026-09-01, or a time, as 2026-09-01T09:00." },
                    "start": { "type": "string", "description": "When to begin, a day or a time." },
                    "description": { "type": "string" },
                    "location": { "type": "string" },
                    "status": {
                        "type": "string",
                        "enum": ["NEEDS-ACTION", "IN-PROCESS", "COMPLETED", "CANCELLED"],
                        "description": "Default NEEDS-ACTION.",
                    },
                },
                "required": ["calendar", "summary"],
            })
        },
        tools::create_todo,
    )
    .consenting(ASK_FIRST)
    .titled("Add a task")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "update_todo",
        "Change a task. Only the fields given are changed. To mark one done, `complete_todo` is \
         shorter and records the completion time for you.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "calendar": calendar_arg(),
                    "uid": uid_arg("task"),
                    "summary": { "type": "string" },
                    "due": { "type": "string", "description": "A day, as 2026-09-01, or a time, as 2026-09-01T09:00." },
                    "start": { "type": "string", "description": "A day or a time." },
                    "description": { "type": "string", "description": "Empty text clears it." },
                    "location": { "type": "string", "description": "Empty text clears it." },
                    "status": {
                        "type": "string",
                        "enum": ["NEEDS-ACTION", "IN-PROCESS", "COMPLETED", "CANCELLED"],
                    },
                },
                "required": ["calendar", "uid"],
            })
        },
        tools::update_todo,
    )
    .consenting(ASK_FIRST)
    .titled("Change a task")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "complete_todo",
        "Mark a task done, and record the moment. This is what to call when somebody says a \
         task is finished.",
        || {
            json!({
                "type": "object",
                "properties": { "calendar": calendar_arg(), "uid": uid_arg("task") },
                "required": ["calendar", "uid"],
            })
        },
        tools::complete_todo,
    )
    .consenting(ASK_FIRST)
    .titled("Finish a task")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "delete_todo",
        "Remove a task. To keep it but stop it showing as open, set its status to CANCELLED \
         instead.",
        || {
            json!({
                "type": "object",
                "properties": { "calendar": calendar_arg(), "uid": uid_arg("task") },
                "required": ["calendar", "uid"],
            })
        },
        tools::delete_todo,
    )
    .consenting(ASK_FIRST)
    .titled("Remove a task")
    .doing(Hints::DESTROYS.networked()),
];

/// What the calendar door serves right now: the event tools, the task tools while they are offered,
/// minus the ones a consent switch hid. A tool carries the consent marker when its switch says
/// `enforced`, and its consent paragraph when its switch says `soft` or `enforced`.
///
/// Asked for on each request, so a switch takes effect at once. Nothing here announces the change:
/// the lib asks this again after every tool call and tells the calendar door's clients when the
/// answer moves.
fn calendar_tools() -> Vec<Tool> {
    let offered = offered::offered();
    let tasks = if offered.tasks { TASK_TOOLS } else { &[] };
    EVENT_TOOLS
        .iter()
        .chain(tasks)
        .filter_map(|tool| {
            let switch = match tool.name {
                "create_event" | "update_event" | "create_todo" | "update_todo"
                | "complete_todo" => offered.writing,
                "delete_event" | "delete_todo" => offered.deleting,
                _ => offered::Switch::Soft,
            };
            if switch == offered::Switch::Hidden {
                return None;
            }
            let mut tool = tool.clone();
            tool.confirm = switch == offered::Switch::Enforced;
            if !switch.asks() {
                tool.consent = None;
            }
            Some(tool)
        })
        .collect()
}

const ADMIN_TOOLS: &[Tool] = &[
    Tool::new(
        "set_server",
        "Set which CalDAV server this daemon talks to and who it signs in as. The password is set \
         separately, with `set_password`.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "The CalDAV address, such as https://dav.example.org. The path is found from there, so the bare server address is usually right.",
                    },
                    "user": { "type": "string", "description": "The name the server knows you by, often your mail address." },
                },
                "required": ["url", "user"],
            })
        },
        tools::set_server,
    )
    .titled("Set the server")
    .doing(Hints::WRITES),
    Tool::new(
        "set_password",
        "Put the account's password in the login keyring. Nothing ever reads it back out: no tool \
         returns it, and the status card says only whether one is stored.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "password": {
                        "type": "string",
                        "format": "password",
                        "description": "The CalDAV password. Many providers want an app password here rather than the one you log in with.",
                    },
                },
                "required": ["password"],
            })
        },
        tools::set_password,
    )
    .titled("Set the password")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "test_connection",
        "Connect to the server and list what is there. This is the one call that proves the address, \
         the user name, and the password all work together.",
        || json!({ "type": "object", "additionalProperties": false }),
        tools::test_connection,
    )
    .titled("Test the connection")
    .doing(Hints::READS.networked()),
    Tool::new(
        "offer_tools",
        "Which of the calendar tools that change something an agent gets. `writing` covers the tools \
         that add an entry or change one, including finishing a task. `deleting` covers the tools \
         that remove one. Each takes one of four values.\n\n\
         `hidden` hides the tools. An agent does not see them, and a call to one fails.\n\n\
         `free` is no consent. The agent gets the tools, and nothing tells it to ask the person \
         first.\n\n\
         `soft` is soft consent. The agent gets the tools, and each tool's own description tells it \
         to show the person what it will do and to wait for a yes. Agents usually obey that. \
         Nothing makes them.\n\n\
         `enforced` is enforced consent. The agent gets the tools, and each one is marked so that \
         the client must put every call to the person, whatever the agent decides. Claude Code \
         obeys the mark today; other clients ignore it.\n\n\
         This tool changes only the values you give it. The tools that only read are always offered.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "writing": switch_arg(1, "`create_event`, `update_event`, `create_todo`, `update_todo`, and `complete_todo`. An entry lands on your own server and nobody else is told."),
                    "deleting": switch_arg(2, "`delete_event` and `delete_todo`. A removed entry is gone from the server."),
                },
            })
        },
        tools::offer_tools,
    )
    .titled("Active consent")
    .doing(Hints::WRITES)
    .grouped("Active consent"),
    Tool::new(
        "offer_tasks",
        "Offer the task tools on the calendar door, or stop offering them. Switched off, the five \
         task tools leave that door's list entirely and an agent connecting there sees only the \
         calendar. Nothing on the server changes, and switching it back brings them back.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tasks": { "type": "boolean", "description": "true offers the task tools, false takes them off the calendar door. The status card reports the current state under the same name." },
                },
                "required": ["tasks"],
            })
        },
        tools::offer_tasks,
    )
    .titled("Offer the task tools")
    .doing(Hints::WRITES),
    Tool::new(
        "forget",
        "Remove the account and delete its password from the keyring. The calendars on the \
         server are untouched; this daemon simply stops knowing about them. The password cannot \
         be recovered from here afterwards.",
        || json!({ "type": "object", "additionalProperties": false }),
        tools::forget,
    )
    .consenting(ASK_FIRST)
    .titled("Forget the account")
    .doing(Hints::DESTROYS)
    .confirming(),
];

// ---- the slash commands a person picks -------------------------------------------------------------

const AGENDA_ARGS: &[Arg] = &[
    Arg::new(
        "range",
        "Which day or days, such as today, tomorrow, or this week. Defaults to today.",
    ),
    Arg::new(
        "calendar",
        "Which calendar, by the name `list_calendars` gives it. Without it, all of them.",
    ),
];

const SCHEDULE_ARGS: &[Arg] = &[
    Arg::new("summary", "What the appointment is called.").required(),
    Arg::new(
        "length",
        "How long it needs, such as 30 minutes or 2 hours.",
    )
    .required(),
    Arg::new(
        "window",
        "Where to look for the slot, such as this week. Defaults to the next two weeks.",
    ),
    Arg::new(
        "calendar",
        "Which calendar to book it in, by the name `list_calendars` gives it.",
    ),
];

const CONFLICTS_ARGS: &[Arg] = &[
    Arg::new(
        "range",
        "Which day or days to check. Defaults to this week.",
    ),
    Arg::new(
        "calendar",
        "Which calendar, by the name `list_calendars` gives it. Without it, all of them.",
    ),
];

/// Three commands, each for a job where the instruction is long and the order of the calls matters.
/// None offers completion: every argument is a calendar name, a date, or free text, and a calendar
/// name lives only on the server.
const PROMPTS: &[Prompt] = &[
    Prompt::new(
        "agenda",
        "What you have on, appointments and what is due, in one list in time order.",
        AGENDA_ARGS,
        prompts::agenda,
    )
    .titled("What I have on"),
    Prompt::new(
        "schedule",
        "Find a free slot for something, offer it, and book only the one you pick.",
        SCHEDULE_ARGS,
        prompts::schedule,
    )
    .titled("Find me a slot"),
    Prompt::new(
        "conflicts",
        "What overlaps, what leaves no time to travel, and what will not hold.",
        CONFLICTS_ARGS,
        prompts::conflicts,
    )
    .titled("What clashes"),
];

/// What a client that connects to the calendar door is told. The sentence about a yes names only
/// the kinds of change whose switch is `soft` or `enforced`, and it is absent when neither is.
fn calendar_instructions() -> String {
    let offered = offered::offered();
    let changes = match (offered.writing.asks(), offered.deleting.asks()) {
        (true, true) => Some("adds, changes or removes"),
        (true, false) => Some("adds or changes"),
        (false, true) => Some("removes"),
        (false, false) => None,
    };
    let consent = match changes {
        Some(changes) => format!(
            "Every tool that {changes} something needs the person to say yes to that exact action \
             first: name what you are about to do, and wait. One yes is enough here, because \
             nothing on this door reaches another person. "
        ),
        None => String::new(),
    };
    format!(
        "Calendars and tasks on a CalDAV server, read live rather than from a local copy. Call \
         `list_calendars` first: every other tool needs a calendar URL from it, and it also \
         reports this machine's clock and zone. Times come back as the local wall clock with its \
         offset, such as 2026-08-21T16:30:00+02:00. Write one the same way, or with a Z, or with \
         no zone at all, which is read as local. A whole-day event has bare dates instead, such \
         as 2026-08-21, and it ends on the day after the last one, which is how iCalendar \
         counts. {consent}There is no invitation and no attendee; a change lands on the person's \
         own server and nobody else is told. If the person says no to a call, do not rephrase it \
         and ask again; ask them what they want instead. Do not reach this daemon by any other \
         route, such as a script on its socket: that is the same act without the person's yes."
    )
}

// `described` is the line systemd shows; `instructing` and `asking_instructions` give what the model
// is told on connecting. They
// are different audiences, and each door says its own, because a client that arrived at the admin door
// should not be told to start by listing calendars it cannot reach from there.
const DOORS: &[Door] = &[
    Door::asking(None, calendar_tools)
        .described("caldav MCP - calendars and tasks, for an agent")
        .asking_instructions(calendar_instructions)
        .prompts(PROMPTS),
    Door::new(Some("admin"), ADMIN_TOOLS)
        .described("caldav MCP - the admin door, where a person sets the server and the password")
        .instructing(
            "The CalDAV account this daemon signs in with: which server, which user, and the \
             password. Set the server with `set_server`, then the password with `set_password`, then \
             call `test_connection`, which is the one call that proves all three work together. No \
             tool here returns the password, and nothing anywhere reads one back out.",
        ),
];

struct CalDav;

impl Mcp for CalDav {
    const NAME: &'static str = "caldav";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn doors() -> &'static [Door] {
        DOORS
    }

    /// Settings only, and never a request to the server. A page reads this on every load and subscribes
    /// to it, so a status that connected would make an unreachable server into a page that hangs.
    fn status() -> Value {
        let mut out = config::status();
        // Under the names the admin tools take, so the Cockpit form's switches start at the truth.
        if let Some(switches) = offered::describe(offered::offered()).as_object() {
            for (key, value) in switches {
                out[key] = value.clone();
            }
        }
        out
    }
}

fn main() -> ! {
    mcp::run::<CalDav>()
}
