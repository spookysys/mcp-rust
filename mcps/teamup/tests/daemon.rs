//! Integration tests for the Teamup backend, each driving the real binary over a real socket.
//!
//! No test here reaches Teamup. What is tested is everything up to the moment a request would be sent:
//! which tools each door offers, which calendar key is accepted, what the status card says, and that a
//! tool called before the setup is done says so in a sentence a person can act on rather than hanging
//! or panicking. The work either side of that - the shape check on a key, the whole-day rule on a
//! start and end - is tested in the unit tests beside the code.
//!
//! Nothing here calls `set_api_key` or `forget` either, and that is deliberate: both write to the login
//! keyring, and a test run must not leave a credential in a person's keyring or ask them to unlock it.
//! `add_calendar`, `remove_calendar`, and `offer_tools` only write a settings file, so those are driven
//! here.
//!
//! The daemon keeps its settings under `$XDG_CONFIG_HOME`, so this binary points that at a directory of
//! its own before it starts anything. Otherwise a test run would rewrite the developer's real setup,
//! which is the sort of thing you only notice afterwards.

use std::sync::{Mutex, MutexGuard, Once};

use mcp::json;
use mcp::testing::{Conn, Daemon};

/// A daemon, and the lock that makes this test the only one running.
///
/// Every daemon here reads the same settings file, because they live under `$XDG_CONFIG_HOME` and that
/// is one directory per process, not one per test. The same lock is what makes setting the variable
/// safe: a child inherits this process's environment, so the variable has to be set here rather than
/// passed in, and no spawn may run while it is being written.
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
        let settings = mcp::testing::run_dir(env!("CARGO_TARGET_TMPDIR"), "teamup-tests");
        let _ = std::fs::remove_dir_all(&settings);
        // SAFETY: the lock above means no other thread of this binary is running a test, so none is
        // spawning a process or reading the environment. `Once` means this runs exactly once.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &settings) };
    });
    Alone {
        daemon: Daemon::start(env!("CARGO_BIN_EXE_teamupd"), "teamup"),
        _held: held,
    }
}

/// The names of the tools a door offers.
fn tool_names(conn: &mut Conn) -> Vec<String> {
    conn.list_all("tools/list", "tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("a name").to_owned())
        .collect()
}

/// What a failed call said, which is where every message a person has to act on arrives.
fn failure(reply: &mcp::Value) -> String {
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    reply["result"]["content"][0]["text"]
        .as_str()
        .expect("a message")
        .to_owned()
}

/// The calendar door serves the event tools, reads before writes.
///
/// The order is the requirement, not decoration: a door is sorted by what each tool does to the world,
/// so the reads come first and the one that removes an event last.
#[test]
fn the_calendar_door_lists_its_tools_with_the_reads_before_the_writes() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();

    assert_eq!(
        tool_names(&mut calendar),
        [
            "list_calendars",
            "list_events",
            "create_event",
            "update_event",
            "delete_event"
        ]
    );
}

/// The admin door serves the setup, and nothing that reads a calendar.
#[test]
fn the_admin_door_serves_the_setup_and_nothing_else() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    assert_eq!(
        tool_names(&mut admin),
        [
            "set_api_key",
            "add_calendar",
            "remove_calendar",
            "test_connection",
            "offer_tools",
            "forget"
        ]
    );
}

/// The doors do not nest. An agent given the calendar door cannot change what this daemon serves, and
/// a page at the admin door cannot read an event.
#[test]
fn neither_door_can_call_the_other_ones_tools() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();
    let mut admin = daemon.door("admin");
    admin.open();

    assert_eq!(
        calendar.tool("add_calendar", json!({ "key": "ksabc" }))["error"]["message"],
        "no such tool: add_calendar"
    );
    assert_eq!(
        admin.tool(
            "list_events",
            json!({ "calendar": "x", "from": "1", "to": "2" })
        )["error"]["message"],
        "no such tool: list_events"
    );
}

/// Every tool that needs Teamup says what a person has to do, and says it as a failed call.
///
/// A failed call is the requirement: the model reads the message and can act on it, where a transport
/// error or a hung connection tells it nothing. `list_calendars` has no calendar argument, so its first
/// missing thing is the API key; the others name the calendar first, because the calendar check is
/// local and must refuse before the keyring is opened.
#[test]
fn every_tool_called_before_setup_says_what_is_missing() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();

    let said = failure(&calendar.tool("list_calendars", json!({})));
    assert!(said.contains("no API key"), "{said}");
    assert!(said.contains("Cockpit"), "{said}");

    for (name, args) in [
        (
            "list_events",
            json!({ "calendar": "ksabc", "from": "2026-10-01", "to": "2026-10-02" }),
        ),
        (
            "create_event",
            json!({ "calendar": "ksabc", "summary": "x", "start": "2026-10-01", "end": "2026-10-01" }),
        ),
        ("update_event", json!({ "calendar": "ksabc", "uid": "1" })),
        ("delete_event", json!({ "calendar": "ksabc", "uid": "1" })),
    ] {
        let said = failure(&calendar.tool(name, args));
        assert!(
            said.contains("no calendar `ksabc` is set up"),
            "{name} said: {said}"
        );
        assert!(
            said.contains("add_calendar"),
            "{name} must say where to go: {said}"
        );
    }
}

/// A calendar not in the list is refused by name even after another one is added, and one that is
/// listed gets as far as the API key before it fails. The list is what keeps a key read out of a mail
/// from reaching the API.
#[test]
fn a_calendar_key_outside_the_list_never_reaches_the_api() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();
    let mut admin = daemon.door("admin");
    admin.open();

    admin.tool("add_calendar", json!({ "key": "ks0123456789abcdef" }));
    assert_eq!(
        admin.resource(mcp::STATUS)["calendars"],
        json!(["ks0123456789abcdef"]),
        "the card lists what is served"
    );

    let said = failure(&calendar.tool(
        "list_events",
        json!({ "calendar": "ks00000000000000000", "from": "2026-10-01", "to": "2026-10-02" }),
    ));
    assert!(said.contains("no calendar `ks00000000000000000`"), "{said}");

    // The listed calendar passes the check, and fails next on the missing API key, never on the list.
    let said = failure(&calendar.tool(
        "list_events",
        json!({ "calendar": "ks0123456789abcdef", "from": "2026-10-01", "to": "2026-10-02" }),
    ));
    assert!(said.contains("no API key"), "{said}");

    admin.tool("remove_calendar", json!({ "key": "ks0123456789abcdef" }));
    assert_eq!(
        admin.resource(mcp::STATUS)["calendars"],
        json!([]),
        "removing takes it off the card"
    );
}

/// A key that is not shaped like one is refused where it is read, with what to paste instead.
#[test]
fn a_key_that_could_address_another_path_is_refused_by_add_calendar() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    let said = failure(&admin.tool("add_calendar", json!({ "key": "ksabc/../x" })));
    assert!(said.contains("not a calendar key"), "{said}");
    assert!(said.contains("teamup.com/ks0123456789abcdef"), "{said}");
    assert_eq!(
        admin.resource(mcp::STATUS)["calendars"],
        json!([]),
        "nothing was added: {said}"
    );
}

/// With nothing set up, the card says so and names the first step.
///
/// The card names the address the key comes from, so a person reading it can act without opening the
/// docs. Nothing here asserts what the keyring said, because that depends on the machine: a test run
/// must not require a keyring, and one that exists may already hold a key of its own.
#[test]
fn an_unconfigured_card_says_what_to_do_next() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    let status = admin.resource(mcp::STATUS);
    assert_eq!(status["configured"], false, "{status}");
    assert_eq!(status["calendars"], json!([]), "{status}");
    assert!(
        status["next"]
            .as_str()
            .unwrap_or_default()
            .contains("teamup.com/api-keys"),
        "{status}"
    );
}

/// `forget` deletes a key that cannot be recovered, so the client is told to put every call to the
/// person. `Tool::confirming` is the half a client enforces, where the description is the half a model
/// reads.
#[test]
fn forgetting_the_setup_is_marked_for_the_client_to_confirm() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    let tools = admin.list_all("tools/list", "tools");
    let forget = tools
        .iter()
        .find(|tool| tool["name"] == "forget")
        .expect("forget");
    assert_eq!(
        forget["_meta"]["anthropic/requiresUserInteraction"], true,
        "{forget}"
    );
    assert_eq!(forget["annotations"]["destructiveHint"], true, "{forget}");

    // A read on the same door is not marked, so the marker is a statement about `forget` and not
    // something every tool here carries.
    let test = tools
        .iter()
        .find(|tool| tool["name"] == "test_connection")
        .expect("test_connection");
    assert_eq!(test["_meta"].get("anthropic/requiresUserInteraction"), None);
}

/// With both consent switches at `soft`, a tool that writes to Teamup, or destroys something
/// anywhere, says in its own description that the person must say yes first. The description is
/// where the rule has to be, because a client puts it in front of the model on every listing. A
/// setting of this daemon's own, such as a calendar key, is not in that class, which is why the
/// admin door is checked for destroying only.
///
/// This test puts the switches back where it found them, because every test in this file shares one
/// settings directory.
#[test]
fn every_tool_that_writes_to_teamup_or_destroys_asks_first_in_its_own_words() {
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
            assert_eq!(
                must_ask,
                description.contains("said yes to this exact action"),
                "{name}: {description}"
            );
            assert!(!must_ask || description.contains("not a yes"), "{name}");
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
///
/// This test puts the switches back where it found them, because every test in this file shares one
/// settings directory.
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
    assert!(asks(&listed("update_event").0));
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
    for free in ["create_event", "update_event", "delete_event"] {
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

/// The consent switches on the admin door take the tools that change something off the calendar
/// door, or mark them so the client must put every call to the person. A fresh daemon marks only
/// the delete, and the status reports the switches under the names `offer_tools` takes.
///
/// This test puts the switches back where it found them, because every test in this file shares one
/// settings directory.
#[test]
fn the_consent_switches_hide_the_changing_tools_or_mark_them_to_ask() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();
    calendar.wants_list_changes();
    let mut admin = daemon.door("admin");
    admin.open();
    admin.wants_list_changes();
    let confirming = |conn: &mut Conn, name: &str| {
        conn.list_all("tools/list", "tools")
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not listed"))["_meta"]["anthropic/requiresUserInteraction"]
            == true
    };

    // The calendar door's tools are asked for, so it says it may announce a change. The admin door's
    // are fixed, so it promises nothing it could not send.
    assert_eq!(calendar.capabilities()["tools"]["listChanged"], true);
    assert_eq!(admin.capabilities()["tools"].get("listChanged"), None);

    let status = admin.resource(mcp::STATUS);
    assert_eq!(status["writing"], "soft", "{status}");
    assert_eq!(status["deleting"], "enforced", "{status}");
    assert!(
        confirming(&mut calendar, "delete_event"),
        "delete_event does not ask"
    );
    for free in ["create_event", "update_event", "list_events"] {
        assert!(!confirming(&mut calendar, free), "{free} asks");
    }

    admin.text(
        "offer_tools",
        json!({ "writing": "enforced", "deleting": "hidden" }),
    );
    assert_eq!(
        tool_names(&mut calendar),
        [
            "list_calendars",
            "list_events",
            "create_event",
            "update_event"
        ]
    );
    for asks in ["create_event", "update_event"] {
        assert!(confirming(&mut calendar, asks), "{asks} does not ask");
    }
    assert!(
        !confirming(&mut calendar, "list_events"),
        "list_events asks"
    );

    // Refused the way a name that was never declared is: a protocol error, not a tool result.
    assert_eq!(
        calendar.tool("delete_event", json!({ "calendar": "ksabc", "uid": "1" }))["error"]["message"],
        "no such tool: delete_event"
    );
    // The calendar door was told, unasked. Nothing in teamup announces this - the lib noticed.
    assert_eq!(calendar.seen("notifications/tools/list_changed").len(), 1);
    // The admin door was not: its own list did not move.
    assert!(admin.seen("notifications/tools/list_changed").is_empty());

    admin.text("offer_tools", json!({ "writing": "hidden" }));
    assert_eq!(tool_names(&mut calendar), ["list_calendars", "list_events"]);

    // A value that is not a position changes nothing, and the answer names the field.
    let refused = admin.text("offer_tools", json!({ "writing": "maybe" }));
    assert!(refused.contains("writing"), "{refused}");
    assert_eq!(admin.resource(mcp::STATUS)["writing"], "hidden");

    admin.text(
        "offer_tools",
        json!({ "writing": "soft", "deleting": "enforced" }),
    );
    assert_eq!(tool_names(&mut calendar).len(), 5);
    assert!(
        !confirming(&mut calendar, "create_event"),
        "create_event still asks"
    );
    assert_eq!(admin.resource(mcp::STATUS)["deleting"], "enforced");
}

/// Each door tells a connecting model what that door is for. One text for the whole backend would send
/// a page at the admin door off to list calendars it cannot reach from there.
#[test]
fn each_door_says_what_it_is_for_when_a_client_connects() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();
    let mut admin = daemon.door("admin");
    admin.open();

    let on_calendar = calendar
        .instructions()
        .expect("the calendar door instructs");
    let on_admin = admin.instructions().expect("the admin door instructs");

    assert!(on_calendar.contains("list_calendars"), "{on_calendar}");
    assert!(
        on_calendar.contains("wall clock"),
        "the door must say what a time looks like: {on_calendar}"
    );
    assert!(on_admin.contains("set_api_key"), "{on_admin}");
    assert!(
        !on_admin.contains("list_calendars"),
        "the admin door must not send a client to a tool it does not have: {on_admin}"
    );
}
