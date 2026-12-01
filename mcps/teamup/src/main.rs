//! Calendars on Teamup.
//!
//! Nothing is kept here. Every read is a request to Teamup, and every write goes straight to it, so
//! what a tool reports is what is in the calendar at that moment and an event added on a phone a second
//! ago needs no sync to appear. The cost is that every calendar tool needs the network and none of them
//! answers while Teamup is unreachable. That is the trade the other calendar backend here makes too,
//! for the same reason: a calendar is small, it is edited from several devices, and a stale copy of one
//! is worse than no copy.
//!
//! Two doors. The bare `mcp-teamup.sock` serves the calendar: reading, adding, changing, and removing
//! events. `mcp-teamup-admin.sock` serves the setup: the API key, the calendar keys, and a connection
//! test. That is the door the Cockpit page opens. An agent given the bare door cannot change what this
//! daemon serves, and cannot read either key back, because nothing anywhere returns one.
//!
//! Teamup asks two things of every request: an API key, which says which application is asking and
//! comes from teamup.com/api-keys, and a calendar key, which says who may see the calendar and comes
//! from the Sharing page of each calendar. The API key is a secret in the keyring; the calendar keys
//! are settings, because they are also the address every tool call goes by.
//!
//! ```text
//! agent  --> ncat -U             --> mcp-teamup.sock       --> Teamup
//! person --> the Cockpit page    --> mcp-teamup-admin.sock --> the setup
//! ```

mod api;
mod config;
mod offered;
mod tools;

use mcp::{Door, Hints, Mcp, Tool, Value, json};

/// The `calendar` argument every calendar tool takes: which calendar to work in.
fn calendar_arg() -> Value {
    json!({
        "type": "string",
        "description": "The calendar's key, exactly as `list_calendars` returned it.",
    })
}

/// The `uid` argument the tools that address one event take.
fn uid_arg() -> Value {
    json!({
        "type": "string",
        "description": "The event's `uid`, from the tool that listed it. A repeating event comes \
                        back as its instances, and one instance's id carries `-rid-`; changing or \
                        removing that one instance is done with that id.",
    })
}

/// The rule a tool that changes a calendar carries, as the last paragraph of its description.
///
/// It goes with the tool because a client puts the description in front of the model on every
/// `tools/list`. The model meets the rule at each listing, so a long conversation cannot drift away
/// from it. The calendar door says it again in its instructions. On the calendar door, both appear
/// only while the tool's switch is `soft` or `enforced`.
///
/// One yes. Nothing here reaches another person: this backend writes events to the person's own
/// calendars, it sends no invitation, and Teamup tells nobody else about a change by itself.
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

/// Every tool the calendar door can offer: reads first, then the writes, then the one that removes.
/// A door is sorted by what each tool does to the world. `calendar_tools` decides which of these
/// the door serves.
const CALENDAR_TOOLS: &[Tool] = &[
    Tool::new(
        "list_calendars",
        "Every calendar this daemon is set up with, with the key each other tool needs, the name and \
         the sub-calendars as Teamup says them, and this machine's clock and zone. Start here.",
        || json!({ "type": "object", "additionalProperties": false }),
        tools::list_calendars,
    )
    .titled("List the calendars")
    .doing(Hints::READS.networked()),
    Tool::new(
        "list_events",
        "The events between two moments, oldest first. Teamup does the filtering, so a wide window \
         costs the same here as a narrow one costs on the server. Times come back as the local wall \
         clock with its offset, and a repeating event comes back as its instances.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "calendar": calendar_arg(),
                    "from": { "type": "string", "description": "Start of the window, such as 2026-10-01T00:00 for local midnight, or with a Z for UTC." },
                    "to": { "type": "string", "description": "End of the window, written the same way." },
                },
                "required": ["calendar", "from", "to"],
            })
        },
        tools::list_events,
    )
    .titled("List events")
    .doing(Hints::READS.networked()),
    Tool::new(
        "create_event",
        "Add an event, and return the `uid` that addresses it afterwards. Teamup puts every event \
         in one of the calendar's sub-calendars; leave `subcalendar` out to use the first one.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "calendar": calendar_arg(),
                    "summary": { "type": "string", "description": "What the event is called." },
                    "start": { "type": "string", "description": "When it starts, as 2026-10-01T14:30. A time with no zone is read as local; add a Z or an offset to say otherwise. A bare date, as 2026-10-01, makes a whole-day event." },
                    "end": { "type": "string", "description": "When it ends, in the same form as `start`. For a whole-day event, the last day, included: a one-day event on the 21st has `end` the same as `start`." },
                    "description": { "type": "string", "description": "The notes, written in markdown." },
                    "location": { "type": "string" },
                    "who": { "type": "string", "description": "Who is coming, as Teamup shows it on the event." },
                    "subcalendar": { "type": "string", "description": "Which sub-calendar of this calendar the event goes in, by its id or its name from `list_calendars`. Default the first one." },
                },
                "required": ["calendar", "summary", "start", "end"],
            })
        },
        tools::create_event,
    )
    .consenting(ASK_FIRST)
    .titled("Add an event")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "update_event",
        "Change an event. Only the fields given are changed and the rest are left as they are. \
         Passing empty text for `description`, `location`, or `who` clears it. To change one \
         instance of a repeating event, pass that instance's id, the one carrying `-rid-`.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "calendar": calendar_arg(),
                    "uid": uid_arg(),
                    "summary": { "type": "string" },
                    "start": { "type": "string", "description": "A time with no zone is read as local. A bare date, as 2026-10-01, makes it a whole-day event; then give `end` as a bare date too, the last day, included." },
                    "end": { "type": "string", "description": "In the same form as `start`." },
                    "description": { "type": "string", "description": "The notes, written in markdown. Empty text clears it." },
                    "location": { "type": "string", "description": "Empty text clears it." },
                    "who": { "type": "string", "description": "Empty text clears it." },
                    "subcalendar": { "type": "string", "description": "Move the event to this sub-calendar of the calendar, by its id or its name." },
                },
                "required": ["calendar", "uid"],
            })
        },
        tools::update_event,
    )
    .consenting(ASK_FIRST)
    .titled("Change an event")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "delete_event",
        "Remove an event by its `uid`. It does not go to a bin; Teamup has it or it does not. \
         For a repeating event, the id of one instance removes only that instance.",
        || {
            json!({
                "type": "object",
                "properties": { "calendar": calendar_arg(), "uid": uid_arg() },
                "required": ["calendar", "uid"],
            })
        },
        tools::delete_event,
    )
    .consenting(ASK_FIRST)
    .titled("Remove an event")
    .doing(Hints::DESTROYS.networked()),
];

/// What the calendar door serves right now: the tools, minus the ones a consent switch hid. A tool
/// carries the consent marker when its switch says `enforced`, and its consent paragraph when its
/// switch says `soft` or `enforced`.
///
/// Asked for on each request, so a switch takes effect at once. Nothing here announces the change:
/// the lib asks this again after every tool call and tells the calendar door's clients when the
/// answer moves.
fn calendar_tools() -> Vec<Tool> {
    let offered = offered::offered();
    CALENDAR_TOOLS
        .iter()
        .filter_map(|tool| {
            let switch = match tool.name {
                "create_event" | "update_event" => offered.writing,
                "delete_event" => offered.deleting,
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
        "set_api_key",
        "Store the API key this daemon shows Teamup on every request. It comes free from \
         teamup.com/api-keys and is one key for every calendar. It goes in the login keyring, and \
         nothing ever reads it back out: no tool returns it, and the status card says only whether one \
         is stored.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "api_key": {
                        "type": "string",
                        "format": "password",
                        "description": "The API key from teamup.com/api-keys.",
                    },
                },
                "required": ["api_key"],
            })
        },
        tools::set_api_key,
    )
    .titled("Set the API key")
    .doing(Hints::WRITES),
    Tool::new(
        "add_calendar",
        "Add one calendar key to the list this daemon serves, one key per calendar. The key is the \
         last part of a share link from that calendar's Settings, then Sharing, and a paste of the \
         whole link is accepted. The key is checked for its shape here; `test_connection` is the call \
         that proves it works.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "key": {
                        "type": "string",
                        "description": "A calendar key, as ks0123456789abcdef, or the 6-character \
                                        identifier beside it, or the share link it came from.",
                    },
                },
                "required": ["key"],
            })
        },
        tools::add_calendar,
    )
    .titled("Add a calendar")
    .doing(Hints::WRITES),
    Tool::new(
        "remove_calendar",
        "Take one calendar key off the list this daemon serves. The calendar on Teamup is untouched, \
         and the key can be added again at any time.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "key": { "type": "string", "description": "The calendar key, as `list_calendars` shows it." },
                },
                "required": ["key"],
            })
        },
        tools::remove_calendar,
    )
    .titled("Remove a calendar")
    .doing(Hints::WRITES),
    Tool::new(
        "test_connection",
        "Ask Teamup for every configured calendar's name and sub-calendars. This is the one call that \
         proves the API key and the calendar keys all work together.",
        || json!({ "type": "object", "additionalProperties": false }),
        tools::test_connection,
    )
    .titled("Test the connection")
    .doing(Hints::READS.networked()),
    Tool::new(
        "offer_tools",
        "Which of the calendar tools that change something an agent gets. `writing` covers the tools \
         that add an event or change one. `deleting` covers the tool that removes one. Each takes \
         one of four values.\n\n\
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
                    "writing": switch_arg(1, "`create_event` and `update_event`. An event lands in your own calendar, and this daemon sends no invitation."),
                    "deleting": switch_arg(2, "`delete_event`. A removed event is gone from Teamup."),
                },
            })
        },
        tools::offer_tools,
    )
    .titled("Active consent")
    .doing(Hints::WRITES)
    .grouped("Active consent"),
    Tool::new(
        "forget",
        "Remove the calendar keys from the settings and delete the API key from the keyring. \
         Nothing on Teamup changes; this daemon simply stops knowing about the calendars. The \
         API key cannot be recovered from here afterwards.",
        || json!({ "type": "object", "additionalProperties": false }),
        tools::forget,
    )
    .consenting(ASK_FIRST)
    .titled("Forget the setup")
    .doing(Hints::DESTROYS)
    .confirming(),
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
        "Calendars on Teamup, read live rather than from a local copy. Call `list_calendars` \
         first: every other tool needs a calendar key from it, and it also reports this machine's \
         clock and zone. Times come back as the local wall clock with its offset, such as \
         2026-08-21T16:30:00+02:00. Write one the same way, or with a Z, or with no zone at all, \
         which is read as local. A whole-day event has bare dates instead, such as 2026-08-21, and \
         `end` is its last day, included: a one-day event on the 21st has `end` the same as \
         `start`. A repeating event comes back as its instances, each id shaped \
         `<event>-rid-<seconds>`, and one instance is changed or removed by passing that id back. \
         {consent}If the person says no to a call, do not rephrase it and ask again; ask them what \
         they want instead. Do not reach this daemon by any other route, such as a script on its \
         socket: that is the same act without the person's yes."
    )
}

// `described` is the line systemd shows; `instructing` and `asking_instructions` give what the model
// is told on connecting. They are different audiences, and each door says its own, because a client
// that arrived at the admin door should not be told to begin by listing calendars it cannot reach
// from there.
const DOORS: &[Door] = &[
    Door::asking(None, calendar_tools)
        .described("teamup MCP - calendars on Teamup, for an agent")
        .asking_instructions(calendar_instructions),
    Door::new(Some("admin"), ADMIN_TOOLS)
        .described("teamup MCP - the admin door, where a person sets the API key and the calendar keys")
        .instructing(
            "The Teamup setup this daemon serves calendars with: one API key from teamup.com/api-keys, \
             and one calendar key per calendar, from each calendar's Settings, then Sharing. Set the \
             API key with `set_api_key`, then add the calendars with `add_calendar`, then call \
             `test_connection`, which is the one call that proves they all work together. No tool here \
             returns either key, and nothing anywhere reads a secret back out.",
        ),
];

struct TeamupMcp;

impl Mcp for TeamupMcp {
    const NAME: &'static str = "teamup";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn doors() -> &'static [Door] {
        DOORS
    }

    /// Settings only, and never a request to Teamup. A page reads this on every load and subscribes to
    /// it, so a status that connected would make an unreachable server into a page that hangs.
    fn status() -> Value {
        let mut out = config::status();
        // Under the names `offer_tools` takes, so the Cockpit form's switches start at the truth.
        if let Some(switches) = offered::describe(offered::offered()).as_object() {
            for (key, value) in switches {
                out[key] = value.clone();
            }
        }
        out
    }
}

fn main() -> ! {
    mcp::run::<TeamupMcp>()
}
