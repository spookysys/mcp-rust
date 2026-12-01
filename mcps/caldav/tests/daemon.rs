//! Integration tests for the calendar backend, each driving the real binary over a real socket.
//!
//! No test here reaches a CalDAV server. What is tested is everything up to the moment a request would
//! be sent: which tools each door offers, what the status card says, and that a tool called before the
//! account is set up says so in a sentence a person can act on rather than hanging or panicking. The
//! protocol work either side of that is tested in the unit tests, against captured server answers.
//!
//! The daemon keeps its settings under `$XDG_CONFIG_HOME`, so this binary points that at a directory of
//! its own before it starts anything. Otherwise a test run would rewrite the developer's real calendar
//! account, which is the sort of thing you only notice afterwards.

use std::sync::{Mutex, MutexGuard, Once};

use mcp::json;
use mcp::testing::{Conn, Daemon};

/// A daemon, and the lock that makes this test the only one running.
///
/// Every daemon here reads and writes the same account file, because the settings live under
/// `$XDG_CONFIG_HOME` and that is one directory per process, not one per test. Two tests running at
/// once would then see each other's account. Holding one lock for the whole of each test makes them
/// run one at a time, and the test that sets an account up forgets it again at the end, so the order
/// does not matter either.
///
/// The same lock is what makes setting `XDG_CONFIG_HOME` safe. A child inherits this process's
/// environment, so the variable has to be set here rather than passed in; `Command::spawn` reads that
/// environment, so no spawn may run while it is being written.
struct Alone {
    daemon: Daemon,
    _held: MutexGuard<'static, ()>,
}

impl std::ops::Deref for Alone {
    type Target = Daemon;

    fn deref(&self) -> &Daemon {
        &self.daemon
    }
}

fn daemon() -> Alone {
    static PREPARED: Once = Once::new();
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    let held = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    PREPARED.call_once(|| {
        let settings = mcp::testing::run_dir(env!("CARGO_TARGET_TMPDIR"), "caldav-tests");
        let _ = std::fs::remove_dir_all(&settings);
        // SAFETY: the lock above means no other thread of this binary is running a test, so none is
        // spawning a process or reading the environment. `Once` means this runs exactly once.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &settings) };
    });
    Alone {
        daemon: Daemon::start(env!("CARGO_BIN_EXE_caldavd"), "caldav"),
        _held: held,
    }
}

/// The names of the tools a door offers.
fn tool_names(conn: &mut Conn) -> Vec<String> {
    let mut names: Vec<String> = conn
        .list_all("tools/list", "tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect();
    names.sort();
    names
}

/// `cargo xtask install` writes every unit from this list, so it is the one place a door is named.
#[test]
fn the_daemon_reports_the_doors_it_declares_and_serves_none() {
    let dir = std::env::temp_dir().join(format!("mcp-caldav-doors-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp runtime dir");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_caldavd"))
        .env("XDG_RUNTIME_DIR", &dir)
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_PID")
        .arg("--doors")
        .output()
        .expect("the daemon runs");
    assert!(out.status.success(), "{out:?}");
    assert!(
        !dir.join("mcp-caldav.sock").exists(),
        "--doors bound a socket instead of only reporting"
    );
    let _ = std::fs::remove_dir_all(&dir);

    let said = String::from_utf8_lossy(&out.stdout);
    let doors: Vec<Vec<&str>> = said
        .lines()
        .map(|line| line.split('\t').collect())
        .collect();
    assert_eq!(doors.len(), 2, "caldav declares two doors: {said}");
    assert_eq!(doors[0][0..2], ["main", "mcp-caldav"], "{said}");
    assert_eq!(doors[1][0..2], ["admin", "mcp-caldav-admin"], "{said}");
}

/// With both consent switches at `soft`, a tool that writes to the server, or destroys something
/// anywhere, says in its own description that the person must say yes first. The description is
/// where the rule has to be, because a client puts it in front of the model on every listing. A
/// setting of this daemon's own, such as the server address, is not in that class, which is why the
/// admin door is checked for destroying only.
#[test]
fn every_tool_that_writes_to_the_server_or_destroys_asks_first_in_its_own_words() {
    let daemon = daemon();
    let mut switches = daemon.door("admin");
    switches.open();
    switches.text(
        "offer_tools",
        json!({ "writing": "soft", "deleting": "soft" }),
    );
    for door in [None, Some("admin")] {
        let mut conn = match door {
            None => daemon.connect(),
            Some(name) => daemon.door(name),
        };
        conn.open();
        for tool in conn.list_all("tools/list", "tools") {
            let name = tool["name"].as_str().unwrap_or_default();
            let hints = &tool["annotations"];
            let must_ask = match door {
                None => hints["readOnlyHint"].as_bool() != Some(true),
                Some(_) => hints["destructiveHint"].as_bool() == Some(true),
            };
            let description = tool["description"].as_str().unwrap_or_default();
            assert!(
                !must_ask || description.contains("said yes"),
                "{name} changes something and does not ask first: {description}"
            );
        }
    }
    switches.text(
        "offer_tools",
        json!({ "writing": "soft", "deleting": "enforced" }),
    );
}

/// The consent wording follows the switches. A fresh daemon asks before a write, in words and with no
/// marker, and before a delete. In `free` neither the description nor the door's instructions ask. A
/// client reads the instructions when it connects, so each position is read on a new connection.
#[test]
fn the_consent_wording_is_there_only_while_the_switch_asks() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    let listed = |name: &str| {
        let mut calendar = daemon.connect();
        calendar.open();
        let tool = calendar
            .list_all("tools/list", "tools")
            .into_iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not listed"));
        let instructions = calendar.instructions().expect("instructions").to_owned();
        (tool, instructions)
    };
    let asks = |tool: &mcp::Value| {
        tool["description"]
            .as_str()
            .unwrap_or("")
            .contains("said yes to this exact action")
    };

    // The start: writing asks in words, with no marker, and deleting asks.
    let (create, instructions) = listed("create_event");
    assert!(asks(&create), "{create}");
    assert!(
        create["_meta"]
            .get("anthropic/requiresUserInteraction")
            .is_none(),
        "{create}"
    );
    assert!(asks(&listed("delete_event").0));
    assert!(
        instructions.contains("Every tool that adds, changes or removes something"),
        "{instructions}"
    );

    admin.text("offer_tools", json!({ "writing": "free" }));
    let (create, instructions) = listed("create_event");
    assert!(!asks(&create), "{create}");
    assert!(
        instructions.contains("Every tool that removes something needs the person to say yes"),
        "{instructions}"
    );

    admin.text(
        "offer_tools",
        json!({ "writing": "free", "deleting": "free" }),
    );
    for free in ["create_event", "update_todo", "delete_event", "delete_todo"] {
        let (tool, instructions) = listed(free);
        assert!(!asks(&tool), "{free} still asks: {tool}");
        assert!(
            tool["_meta"]
                .get("anthropic/requiresUserInteraction")
                .is_none(),
            "{free} is still marked: {tool}"
        );
        assert!(
            !instructions.contains("say yes"),
            "the door still asks: {instructions}"
        );
        assert!(
            instructions.contains("do not rephrase it and ask again"),
            "{instructions}"
        );
        assert!(
            instructions.contains("Do not reach this daemon by any other route"),
            "{instructions}"
        );
    }

    admin.text(
        "offer_tools",
        json!({ "writing": "soft", "deleting": "enforced" }),
    );
}

/// Each door is its own MCP. A door that offered both sets would make the split pointless, and one
/// that offered the wrong set would be worse than no split at all.
#[test]
fn the_calendar_door_cannot_reconfigure_the_account_and_the_admin_door_cannot_read_the_calendar() {
    let daemon = daemon();

    let mut calendar = daemon.connect();
    calendar.open();
    let calendar_tools = tool_names(&mut calendar);
    assert_eq!(
        calendar_tools,
        [
            "complete_todo",
            "create_event",
            "create_todo",
            "delete_event",
            "delete_todo",
            "list_calendars",
            "list_events",
            "list_todos",
            "update_event",
            "update_todo",
        ]
    );

    let mut admin = daemon.door("admin");
    admin.open();
    let admin_tools = tool_names(&mut admin);
    assert_eq!(
        admin_tools,
        [
            "forget",
            "offer_tasks",
            "offer_tools",
            "set_password",
            "set_server",
            "test_connection"
        ]
    );

    // Nothing is on both, which is what "doors do not nest" means in practice.
    assert!(
        !calendar_tools.iter().any(|name| admin_tools.contains(name)),
        "a tool is on both doors"
    );
}

/// The status card is read on every page load and subscribed to. It must answer from the settings
/// alone: a status that connected would turn an unreachable server into a page that hangs.
#[test]
fn the_status_card_answers_without_a_server() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    let status = admin.resource(mcp::STATUS);
    assert_eq!(status["name"], "caldav");
    // `configured` and `password` are always there, so the page reads one field rather than testing
    // for absence. The server and the user are left out until there are some, because a field with no
    // value is left out everywhere on this wire.
    assert_eq!(status["configured"], false, "{status}");
    assert_eq!(status["password"], false, "{status}");
    assert!(status.get("server").is_none(), "{status}");
}

/// A calendar tool called before anybody has set the account up. The answer has to say what to do,
/// because this is the first thing a new install does.
#[test]
fn a_calendar_tool_with_no_account_says_how_to_set_one_up() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();

    let said = calendar.text("list_calendars", json!({}));
    assert!(
        said.contains("Cockpit"),
        "the message must point at the page: {said}"
    );
    assert!(
        said.contains("server address") || said.contains("no calendar server"),
        "the message must say what is missing: {said}"
    );
}

/// An argument that could send the account's password to a server of somebody else's choosing.
#[test]
fn a_calendar_url_that_is_not_a_url_is_refused_before_anything_is_sent() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();

    let reply = calendar.tool(
        "list_events",
        json!({ "calendar": "not a url", "from": "2026-01-01T00:00:00Z", "to": "2026-02-01T00:00:00Z" }),
    );
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let said = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        said.contains("list_calendars"),
        "it must say where a real URL comes from: {said}"
    );
}

/// A time argument that is not a time is refused with a message naming the field, rather than being
/// read as some other moment.
#[test]
fn a_time_that_is_not_a_time_names_the_field_it_came_from() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();

    let said = calendar.text(
        "list_events",
        json!({
            "calendar": "https://dav.example.org/c/",
            "from": "last tuesday",
            "to": "2026-02-01T00:00:00Z",
        }),
    );
    assert!(said.contains("from"), "{said}");
    // The message shows both shapes that work, since either is accepted.
    assert!(
        said.contains("2026-08-21T14:30"),
        "it must show the shape wanted: {said}"
    );
    assert!(
        said.contains('Z'),
        "it must say a zoned time works too: {said}"
    );
}

/// Setting the account up, using it, and forgetting it again. One test rather than four, because they
/// share one settings file and the order is the point.
#[test]
fn an_account_is_set_up_used_and_forgotten() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    // The page watches the status card, so a change to the account must reach it without a poll.
    admin.watch(&[mcp::STATUS]);

    // A server address that is not an address is refused, and nothing is stored.
    let refused = admin.tool(
        "set_server",
        json!({ "url": "dav.example.org", "user": "me" }),
    );
    assert_eq!(refused["result"]["isError"], true, "{refused}");

    let said = admin.text(
        "set_server",
        json!({ "url": "https://dav.example.org", "user": "me@example.org" }),
    );
    assert!(said.contains("me@example.org"), "{said}");
    assert!(
        said.contains("set_password"),
        "it must say what is still missing: {said}"
    );

    let status = admin.resource(mcp::STATUS);
    assert_eq!(status["server"], "https://dav.example.org/");
    assert_eq!(status["user"], "me@example.org");
    assert_eq!(status["password"], false);

    // A calendar tool now gets past "no account" and stops at "no password", which is the next thing
    // for a person to do.
    let mut calendar = daemon.connect();
    calendar.open();
    let said = calendar.text("list_calendars", json!({}));
    assert!(said.contains("password"), "{said}");
    assert!(
        said.contains("me@example.org"),
        "it must name the account: {said}"
    );

    // Forgetting leaves the daemon as it started, so setting up again is a clean slate.
    admin.text("forget", json!({}));
    let status = admin.resource(mcp::STATUS);
    assert_eq!(status["server"], serde_json::Value::Null, "{status}");
    assert_eq!(status["password"], false, "{status}");

    // Two writes changed the card and both told the page. The refused `set_server` told it nothing,
    // which is the half of this worth pinning: a page that redrew on every refused form would flicker.
    let updates = admin.seen("notifications/resources/updated");
    assert_eq!(
        updates.len(),
        2,
        "the page was told {} times: {updates:?}",
        updates.len()
    );
}

/// A daemon serves the same source whichever protocol it was built for. Every test above runs under
/// both builds, so this only has to pin that the handshake names the backend.
#[test]
fn the_daemon_names_itself() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    let named = calendar.open();
    assert_eq!(named["name"], "caldav", "{named}");
}

/// Each door says what it is for, and says something true of itself.
///
/// The bug this pins: one text for the whole backend told whoever connected to the admin door to
/// "call `list_calendars` first", and `list_calendars` is not on that door.
#[test]
fn each_door_tells_a_client_about_itself_and_not_about_the_other() {
    let daemon = daemon();

    let mut calendar = daemon.connect();
    calendar.open();
    let mut admin = daemon.door("admin");
    admin.open();

    let on_calendar = calendar
        .instructions()
        .expect("the calendar door says what it is for");
    let on_admin = admin
        .instructions()
        .expect("the admin door says what it is for");
    assert_ne!(on_calendar, on_admin);

    // Each names a tool it has, and neither sends a client after one it has not.
    assert!(on_calendar.contains("list_calendars"), "{on_calendar}");
    assert!(
        !on_admin.contains("list_calendars"),
        "the admin door has no list_calendars: {on_admin}"
    );
    assert!(on_admin.contains("set_server"), "{on_admin}");
    assert!(
        !on_calendar.contains("set_server"),
        "the calendar door has no set_server: {on_calendar}"
    );

    // The time wording belongs where times are read and written, not on the settings door.
    assert!(on_calendar.contains("offset"), "{on_calendar}");
    // And the admin door says the thing a person setting a password most needs to hear.
    assert!(on_admin.contains("password"), "{on_admin}");
}

/// The task tools can be switched off, and then they are not on the calendar door at all.
///
/// For somebody who keeps a calendar here and their tasks somewhere else. Five tools that will never
/// be called are worse than none: they are five more things for a model to weigh on every turn.
///
/// This test puts the switch back where it found it, because every test in this file shares one
/// settings directory.
#[test]
fn the_task_tools_can_be_switched_off_and_then_they_are_not_there() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();
    calendar.wants_list_changes();
    let mut admin = daemon.door("admin");
    admin.open();
    admin.wants_list_changes();

    const TASK_TOOLS: [&str; 5] = [
        "complete_todo",
        "create_todo",
        "delete_todo",
        "list_todos",
        "update_todo",
    ];

    // The calendar door's tools are asked for, so it says it may announce a change. The admin door's
    // are fixed, so it promises nothing it could not send.
    assert_eq!(calendar.capabilities()["tools"]["listChanged"], true);
    assert_eq!(admin.capabilities()["tools"].get("listChanged"), None);

    assert_eq!(tool_names(&mut calendar).len(), 10);
    assert_eq!(admin.resource(mcp::STATUS)["tasks"], true);

    admin.text("offer_tasks", json!({ "tasks": false }));

    let left = tool_names(&mut calendar);
    for gone in TASK_TOOLS {
        assert!(
            !left.contains(&gone.to_owned()),
            "`{gone}` is still listed: {left:?}"
        );
    }
    for kept in [
        "list_calendars",
        "list_events",
        "create_event",
        "update_event",
        "delete_event",
    ] {
        assert!(
            left.contains(&kept.to_owned()),
            "`{kept}` went with them: {left:?}"
        );
    }
    assert_eq!(left.len(), 5, "{left:?}");

    // Refused the way a name that was never declared is: a protocol error, not a tool result.
    let refused = calendar.tool(
        "list_todos",
        json!({ "calendar": "https://dav.example.org/c/" }),
    );
    assert!(
        refused.get("result").is_none(),
        "a tool off the list ran: {refused}"
    );

    // The calendar door was told, unasked. Nothing in caldav announces this - the lib noticed.
    assert_eq!(calendar.seen("notifications/tools/list_changed").len(), 1);
    // The admin door was not: its own list did not move.
    assert!(admin.seen("notifications/tools/list_changed").is_empty());

    assert_eq!(admin.resource(mcp::STATUS)["tasks"], false);

    // Put it back, for the next test and because that is the other half of the feature.
    admin.text("offer_tasks", json!({ "tasks": true }));
    assert_eq!(tool_names(&mut calendar).len(), 10);
    assert_eq!(calendar.seen("notifications/tools/list_changed").len(), 2);
}

/// The consent switches on the admin door take the tools that change something off the calendar
/// door, or mark them so the client must put every call to the person. A fresh daemon asks for a
/// delete and asks nothing for a write, and the status reports the switches under the
/// names `offer_tools` takes.
///
/// This test puts the switches back where it found them, because every test in this file shares one
/// settings directory.
#[test]
fn the_consent_switches_hide_the_changing_tools_or_mark_them_to_ask() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();
    let mut admin = daemon.door("admin");
    admin.open();
    let confirming = |conn: &mut Conn, name: &str| {
        conn.list_all("tools/list", "tools")
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not listed"))["_meta"]["anthropic/requiresUserInteraction"]
            == true
    };

    let status = admin.resource(mcp::STATUS);
    assert_eq!(status["writing"], "soft", "{status}");
    assert_eq!(status["deleting"], "enforced", "{status}");
    for asks in ["delete_event", "delete_todo"] {
        assert!(confirming(&mut calendar, asks), "{asks} does not ask");
    }
    for free in ["create_event", "update_todo", "list_events"] {
        assert!(!confirming(&mut calendar, free), "{free} asks");
    }

    admin.text(
        "offer_tools",
        json!({ "writing": "enforced", "deleting": "hidden" }),
    );
    let left = tool_names(&mut calendar);
    for gone in ["delete_event", "delete_todo"] {
        assert!(!left.contains(&gone.to_owned()), "`{gone}` is still listed");
    }
    assert_eq!(left.len(), 8, "{left:?}");
    assert!(
        confirming(&mut calendar, "create_event"),
        "create_event does not ask"
    );
    assert!(
        !confirming(&mut calendar, "list_events"),
        "list_events asks"
    );

    // A value that is not a position changes nothing, and the answer names the field.
    let refused = admin.text("offer_tools", json!({ "writing": "maybe" }));
    assert!(refused.contains("writing"), "{refused}");
    assert_eq!(admin.resource(mcp::STATUS)["writing"], "enforced");

    admin.text(
        "offer_tools",
        json!({ "writing": "soft", "deleting": "enforced" }),
    );
    assert_eq!(tool_names(&mut calendar).len(), 10);
    assert!(
        !confirming(&mut calendar, "create_event"),
        "create_event still asks"
    );
}

/// The slash commands belong to the person whose calendar it is, so they are on the calendar door.
/// A person at the admin door is setting up a server, not looking at their week.
#[test]
fn the_calendar_door_offers_the_slash_commands_and_the_admin_door_offers_none() {
    let daemon = daemon();

    let mut calendar = daemon.connect();
    calendar.open();
    let mut names: Vec<String> = calendar
        .list_all("prompts/list", "prompts")
        .iter()
        .filter_map(|prompt| prompt["name"].as_str().map(str::to_owned))
        .collect();
    names.sort();
    assert_eq!(names, ["agenda", "conflicts", "schedule"]);

    let mut admin = daemon.door("admin");
    admin.open();
    assert!(
        admin.list_all("prompts/list", "prompts").is_empty(),
        "the admin door offers a slash command"
    );
}

/// The order the prompt exists to impose: look, offer, wait, and only then write. A booking nobody
/// picked is a change to the person's calendar they never agreed to.
#[test]
fn the_schedule_prompt_offers_a_slot_before_it_books_one() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();

    let reply = calendar.prompt(
        "schedule",
        json!({ "summary": "dentist", "length": "45 minutes" }),
    );
    let text = reply["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no prompt text: {reply}"));

    assert!(
        text.contains("dentist") && text.contains("45 minutes"),
        "{text}"
    );
    assert!(
        text.contains("Book nothing until I have picked one"),
        "{text}"
    );
    // Writing is named, and named last, after the waiting.
    let offer = text.find("Offer me").expect("no offer step");
    let write = text.find("`create_event`").expect("no create step");
    assert!(offer < write, "the prompt books before it offers: {text}");
}

/// A required argument is refused before the render runs. A prompt is built for a person, and there
/// is no model waiting to read an error and recover.
#[test]
fn the_schedule_prompt_refuses_without_something_to_schedule() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();

    let reply = calendar.prompt("schedule", json!({ "length": "1 hour" }));
    assert!(
        reply["error"].is_object() || reply["result"]["isError"].as_bool() == Some(true),
        "a schedule with nothing to schedule was rendered anyway: {reply}"
    );
}

/// The prompt carries this machine's clock, so "today" needs no arithmetic from the model, and it is
/// the wall clock with an offset that every time here uses.
#[test]
fn a_prompt_carries_the_clock_and_the_range_it_was_given() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();

    let reply = calendar.prompt("agenda", json!({ "range": "next Tuesday" }));
    let text = reply["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no prompt text: {reply}"));

    assert!(text.contains("next Tuesday"), "{text}");
    let clock = text
        .split_once("It is ")
        .and_then(|(_, rest)| rest.split_once(" here"))
        .map(|(stamp, _)| stamp)
        .unwrap_or_else(|| panic!("no clock in {text}"));
    let offset = &clock[19..];
    assert!(
        (offset.starts_with('+') || offset.starts_with('-')) && offset.contains(':'),
        "`{clock}` carries no offset, so it names no instant"
    );
}

/// The agenda names `list_todos` only while that tool is on the door. Switched off it is not in the
/// model's tool list at all, and telling it to call one it cannot see would waste a turn.
///
/// This test puts the switch back where it found it, because every test in this file shares one
/// settings directory.
#[test]
fn the_agenda_asks_for_tasks_only_while_the_task_tools_are_offered() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();
    let mut admin = daemon.door("admin");
    admin.open();

    let agenda = |c: &mut Conn| {
        let reply = c.prompt("agenda", json!({}));
        reply["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no prompt text: {reply}"))
            .to_owned()
    };

    assert!(agenda(&mut calendar).contains("`list_todos`"));

    admin.text("offer_tasks", json!({ "tasks": false }));
    let without = agenda(&mut calendar);

    admin.text("offer_tasks", json!({ "tasks": true }));

    assert!(
        !without.contains("`list_todos`"),
        "the agenda still asks for tasks that are not offered: {without}"
    );
    assert!(without.contains("`list_events`"), "{without}");
}
