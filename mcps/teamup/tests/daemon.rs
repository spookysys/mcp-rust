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
//! `add_calendar` and `remove_calendar` only write the settings file, so those two are driven here.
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

/// The tool that removes an event carries the consent rule in its own description, and the tools
/// that add or change one do not.
///
/// An added or changed event reaches nobody and can be changed back, so a question there is one that
/// people learn to click past. A removed event does not go to a bin, so `delete_event` asks for one
/// yes, and the door's instructions say the same.
#[test]
fn only_the_tool_that_removes_something_says_to_ask_first() {
    let daemon = daemon();
    let mut calendar = daemon.connect();
    calendar.open();
    let tools = calendar.list_all("tools/list", "tools");
    let described = |name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("no tool called {name}"))["description"]
            .as_str()
            .expect("a description")
            .to_owned()
    };

    let text = described("delete_event");
    assert!(
        text.contains("said yes to this exact action"),
        "delete_event never asks: {text}"
    );
    assert!(text.contains("not a yes"), "{text}");
    for free in [
        "create_event",
        "update_event",
        "list_calendars",
        "list_events",
    ] {
        assert!(!described(free).contains("said yes"), "{free}");
    }

    let instructions = calendar.instructions().expect("instructions");
    assert!(
        instructions.contains("`delete_event` needs the person to say yes"),
        "{instructions}"
    );
    assert!(
        instructions.contains("Adding or changing an event needs no yes"),
        "{instructions}"
    );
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
