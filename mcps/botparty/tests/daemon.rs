//! These tests exist to demonstrate botparty's reason for being: a single daemon sharing one state
//! across many sessions, and a page that learns of changes by push, not by polling.

use mcp::json;
use mcp::testing::Daemon;

const GUESTS: &str = "mcp://guests";

fn daemon() -> Daemon {
    Daemon::start(env!("CARGO_BIN_EXE_botparty"), "botparty")
}

#[test]
fn a_guest_who_joins_in_one_session_is_there_in_another() {
    let d = daemon();

    let mut first = d.connect();
    first.initialize();
    let mut second = d.connect();
    second.initialize();

    assert_eq!(second.text("guests", json!({})), "nobody yet");

    assert!(
        first
            .text("join", json!({ "name": "claude" }))
            .contains("claude")
    );
    assert_eq!(second.text("guests", json!({})), "claude");

    second.text("join", json!({ "name": "opencode" }));
    assert_eq!(first.text("guests", json!({})), "claude, opencode");

    first.text("leave", json!({ "name": "claude" }));
    assert_eq!(second.text("guests", json!({})), "opencode");
}

#[test]
fn joining_twice_is_not_an_error_and_not_a_second_guest() {
    let d = daemon();
    let mut c = d.connect();
    c.initialize();

    c.text("join", json!({ "name": "claude" }));
    assert!(
        c.text("join", json!({ "name": "claude" }))
            .contains("already here")
    );
    assert_eq!(c.text("guests", json!({})), "claude");
}

#[test]
fn a_subscriber_is_told_when_the_list_changes_without_asking() {
    let d = daemon();

    let mut page = d.connect();
    page.initialize();
    page.call("resources/subscribe", json!({ "uri": GUESTS }));

    // The page is not the one who changed anything; where the notification comes from is the point of
    // this test.
    let mut agent = d.connect();
    agent.initialize();
    agent.text("join", json!({ "name": "claude" }));

    page.expect_update(GUESTS);

    assert_eq!(page.resource(GUESTS)["guests"][0], "claude");
}

#[test]
fn nobody_is_told_about_a_resource_they_did_not_subscribe_to() {
    let d = daemon();

    let mut quiet = d.connect();
    quiet.initialize();

    let mut agent = d.connect();
    agent.initialize();
    agent.text("join", json!({ "name": "claude" }));

    // Force a round trip first, so any notification that was destined for `quiet` has had time to
    // land.
    quiet.call("tools/list", json!({}));
    assert!(
        quiet.notifications().is_empty(),
        "{:?}",
        quiet.notifications()
    );
}

#[test]
fn the_status_resource_counts_the_sessions_that_are_really_attached() {
    let d = daemon();
    let mut one = d.connect();
    one.initialize();

    assert_eq!(one.resource(mcp::STATUS)["sessions"], 1);
    {
        let mut two = d.connect();
        two.initialize();
        assert_eq!(two.resource(mcp::STATUS)["sessions"], 2);
    }
    // `two` is gone now; the registry must have noticed. A closed session counted forever would be a
    // ghost squatting in a slot.
    for _ in 0..50 {
        if one.resource(mcp::STATUS)["sessions"] == 1 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("a closed session was still being counted");
}

#[test]
fn the_everyday_door_cannot_empty_the_room_and_the_admin_door_can() {
    let d = daemon();

    let mut agent = d.connect();
    agent.initialize();
    agent.text("join", json!({ "name": "claude" }));

    let names: Vec<String> = agent.call("tools/list", json!({}))["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(!names.contains(&"clear".to_owned()), "{names:?}");
    assert_eq!(
        agent.tool("clear", json!({}))["error"]["message"],
        "no such tool: clear"
    );
    assert_eq!(agent.text("guests", json!({})), "claude");

    let mut admin = d.connect_admin();
    admin.initialize();
    assert!(admin.text("clear", json!({})).contains("1 guest"));
    assert_eq!(agent.text("guests", json!({})), "nobody yet");
}

#[test]
fn a_watching_page_hears_about_an_admin_change_it_did_not_make() {
    let d = daemon();

    let mut page = d.connect();
    page.initialize();
    page.call("resources/subscribe", json!({ "uri": mcp::STATUS }));

    let mut admin = d.connect_admin();
    admin.initialize();
    admin.text("set_topic", json!({ "topic": "what we are all doing" }));

    page.expect_update(mcp::STATUS);
    assert_eq!(page.resource(mcp::STATUS)["topic"], "what we are all doing");
}

/// Real measurement where the plan only guessed (in Python): the full round trip — read, parse,
/// dispatch, reply, write — over the genuine path, and a regression guard on top. Timings print with
/// `cargo test -- --nocapture perf`.
#[test]
fn a_tool_call_costs_well_under_a_millisecond() {
    let d = daemon();
    let mut c = d.connect();
    c.initialize();

    let rounds = 2_000;
    let started = std::time::Instant::now();
    for _ in 0..rounds {
        c.tool("guests", json!({}));
    }
    let each = started.elapsed() / rounds;

    println!("tools/call round trip: {each:?} (debug build, {rounds} rounds)");
    assert!(
        each < std::time::Duration::from_millis(1),
        "a tool call took {each:?}, which is too slow to build on"
    );
}
