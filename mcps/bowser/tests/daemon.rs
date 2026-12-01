//! Integration tests for the browser backend, each driving the real binary over a real socket.
//!
//! No test here starts Chrome. What is tested is what a client sees before any page is opened: which
//! tools each door offers, what the switch on the admin door does to that list, and that the rules a
//! model has to follow are where a model will meet them. `tests/live.rs` is the other half, and it
//! drives a real browser.
//!
//! The daemon keeps its settings under `$XDG_CONFIG_HOME`, so this binary points that at a directory
//! of its own before it starts anything. Otherwise a test run would rewrite the developer's real
//! browser settings, which is the sort of thing you only notice afterwards.

mod common;

use mcp::json;
use mcp::testing::Conn;

use common::{daemon, tool_names};

/// The page door offers the reads before the writes, which is how a door is sorted here.
#[test]
fn the_page_door_lists_the_reads_before_the_writes() {
    let daemon = daemon();
    let mut page = daemon.connect();
    page.open();

    let names = tool_names(&mut page);
    let reads = [
        "snapshot",
        "find",
        "console_messages",
        "network_requests",
        "screenshot",
        "wait_for",
    ];
    assert_eq!(&names[..reads.len()], &reads, "{names:?}");
    assert!(names.contains(&"click".to_owned()), "{names:?}");
    assert!(names.contains(&"evaluate".to_owned()), "{names:?}");
}

/// Each tool that works on a page takes `tab`. Other agents share the browser, and a call that names
/// no tab is refused while several are open, so a tool without the argument fails for every caller.
/// `upload` was without it once.
#[test]
fn every_page_tool_can_name_its_tab() {
    let daemon = daemon();
    let mut page = daemon.connect();
    page.open();

    for tool in page.list_all("tools/list", "tools") {
        let name = tool["name"].as_str().expect("a name");
        // These open a tab, start an app, or open a window of their own, so no tab is theirs to name.
        if matches!(name, "tabs" | "apps" | "set_app" | "remove_app" | "sign_in") {
            continue;
        }
        assert!(
            tool["inputSchema"]["properties"].get("tab").is_some(),
            "{name} cannot name its tab"
        );
    }
}

/// An agent on the page door sets up an app, as the Cockpit page does on the admin door. An app with
/// no profile named gets a directory of its own. When its program is gone, the list marks it and a
/// start says so, so the agent can tell the person. Nothing here starts a program.
#[test]
fn an_agent_sets_up_an_app_and_hears_when_its_program_is_gone() {
    let daemon = daemon();
    let mut page = daemon.connect();
    page.open();
    let reply = |page: &mut Conn, name: &str, args| {
        let text = page.text(name, args);
        serde_json::from_str::<mcp::Value>(&text).unwrap_or_else(|_| json!({ "error": text }))
    };

    let refused = reply(&mut page, "set_app", json!({ "name": "probe" }));
    assert!(
        refused["error"]
            .as_str()
            .unwrap_or("")
            .contains("needs a `binary`"),
        "{refused}"
    );
    let listed = reply(&mut page, "apps", json!({}));
    assert_eq!(
        listed["apps"],
        json!([]),
        "a refused call must leave no app behind: {listed}"
    );

    let program = std::env::temp_dir().join(format!("mcp-bowser-app-{}", std::process::id()));
    std::fs::write(&program, "").expect("a stand-in program");
    let set = reply(
        &mut page,
        "set_app",
        json!({ "name": "probe", "binary": program.display().to_string() }),
    );
    assert!(
        set["profile"]
            .as_str()
            .unwrap_or("")
            .ends_with("bowser/apps/probe"),
        "an app with no profile named gets a directory of its own: {set}"
    );
    let listed = reply(&mut page, "apps", json!({}));
    assert_eq!(listed["apps"][0]["app"], "probe", "{listed}");
    assert!(listed["apps"][0].get("missing").is_none(), "{listed}");

    std::fs::remove_file(&program).expect("the stand-in program removed");
    let listed = reply(&mut page, "apps", json!({}));
    assert_eq!(listed["apps"][0]["missing"], true, "{listed}");
    let started = reply(
        &mut page,
        "apps",
        json!({ "action": "launch", "app": "probe" }),
    );
    assert!(
        started["error"]
            .as_str()
            .unwrap_or("")
            .contains("remove_app"),
        "{started}"
    );

    reply(&mut page, "remove_app", json!({ "name": "probe" }));
    let listed = reply(&mut page, "apps", json!({}));
    assert_eq!(listed["apps"], json!([]), "{listed}");
}

/// The admin door serves the browser itself, and nothing that reaches a page.
#[test]
fn the_admin_door_sets_up_the_browser_and_reaches_no_page() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    assert_eq!(
        tool_names(&mut admin),
        [
            "sign_in",
            "set_browser",
            "set_app",
            "remove_app",
            "offer_tools",
            "stop_browser"
        ]
    );
}

/// The doors do not nest. An agent given the page door cannot change which profile the browser runs
/// with, and a page at the admin door cannot click anything.
#[test]
fn neither_door_can_call_the_other_ones_tools() {
    let daemon = daemon();
    let mut page = daemon.connect();
    page.open();
    let mut admin = daemon.door("admin");
    admin.open();

    assert_eq!(
        page.tool("set_browser", json!({ "headless": true }))["error"]["message"],
        "no such tool: set_browser"
    );
    assert_eq!(
        admin.tool("click", json!({ "ref": "e1" }))["error"]["message"],
        "no such tool: click"
    );
}

/// Hiding the acting tools takes them off the page door entirely, and an agent there is left with a
/// browser it can read and cannot touch.
///
/// Hidden, not merely refused: a tool an agent can see is a tool it will try, and the refusal would
/// come back as a failure it might work around. A tool that is not on the door is not in its list at
/// all.
#[test]
fn the_acting_tools_can_be_taken_off_the_page_door_and_put_back() {
    let daemon = daemon();
    let mut page = daemon.connect();
    page.open();
    // The lib tells a door's clients when its list moves, and this is the door whose list moves.
    page.wants_list_changes();
    let mut admin = daemon.door("admin");
    admin.open();

    let all = tool_names(&mut page).len();
    assert!(all > 6, "the page door starts with everything: {all}");

    admin.text(
        "offer_tools",
        json!({ "acting": "hidden", "scripting": "hidden" }),
    );
    let reading = tool_names(&mut page);
    assert_eq!(
        reading,
        [
            "snapshot",
            "find",
            "console_messages",
            "network_requests",
            "screenshot",
            "wait_for",
            // Still here with everything else gone, and deliberately: an agent that can only read
            // still meets sites that show nothing until somebody has signed in, and this is how it
            // hands that to the person.
            "sign_in",
        ]
    );
    assert_eq!(
        page.tool("click", json!({ "ref": "e1" }))["error"]["message"],
        "no such tool: click",
        "a tool that is not offered is not there at all"
    );

    // A value that is not a position changes nothing, and the answer names the field.
    let refused = admin.text("offer_tools", json!({ "acting": "maybe" }));
    assert!(refused.contains("acting"), "{refused}");
    assert_eq!(tool_names(&mut page), reading);

    admin.text(
        "offer_tools",
        json!({ "acting": "free", "scripting": "soft" }),
    );
    assert_eq!(tool_names(&mut page).len(), all);
}

/// The status card is settings only. It must answer without starting a browser, because a Cockpit page
/// reads it on every load and subscribes to it.
#[test]
fn the_status_card_answers_without_starting_a_browser() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    let status = admin.resource(mcp::STATUS);
    assert_eq!(status["running"], false, "{status}");
    assert_eq!(status["acting"], "free", "{status}");
    assert_eq!(status["scripting"], "soft", "{status}");
    assert_eq!(status["width"], 1280, "{status}");
}

/// Every tool whose action can send, post, buy, or delete carries the consent rule in its own
/// description, because that is what a client puts in front of the model on every listing.
///
/// The wording asks for one yes, to the action as shown, and only before such an action. A tool
/// that only opens a page, moves the pointer, or manages tabs carries no rule, and no read does.
///
/// The wording follows the switches. In `free` no tool and no door instruction asks for a yes, and
/// no tool is marked. A client reads the instructions when it connects, so each position is read on
/// a new connection.
#[test]
fn the_tools_that_can_reach_somebody_carry_the_consent_rule_while_the_switch_asks() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    let listed = || {
        let mut page = daemon.connect();
        page.open();
        let tools = page.list_all("tools/list", "tools");
        let instructions = page.instructions().expect("instructions").to_owned();
        (tools, instructions)
    };
    let described = |tools: &[mcp::Value], name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("no tool called {name}"))["description"]
            .as_str()
            .expect("a description")
            .to_owned()
    };
    let reaching = [
        "click",
        "type",
        "fill_form",
        "upload",
        "select_option",
        "press_key",
        "handle_dialog",
        "remove_app",
        "evaluate",
    ];
    let plain = [
        "navigate",
        "navigate_back",
        "hover",
        "tabs",
        "apps",
        "set_app",
        "resize",
        "snapshot",
        "find",
        "screenshot",
        "console_messages",
    ];

    // Both switches ask: `acting` at `soft` and `scripting` at `enforced`.
    admin.text(
        "offer_tools",
        json!({ "acting": "soft", "scripting": "enforced" }),
    );
    let (tools, instructions) = listed();
    for name in reaching {
        let text = described(&tools, name);
        assert!(text.contains("signed in as the person"), "{name}: {text}");
        assert!(
            text.contains("If this action sends, posts, buys, or deletes"),
            "{name}: {text}"
        );
        assert!(
            text.contains("clear yes to what you showed"),
            "{name}: {text}"
        );
        assert!(text.contains("blanket consent"), "{name}: {text}");
        assert!(text.contains("not a yes"), "{name}: {text}");
        assert!(!text.contains("second yes"), "{name}: {text}");
    }
    for name in plain {
        let text = described(&tools, name);
        assert!(!text.contains("clear yes"), "{name} asks: {text}");
    }
    assert!(
        instructions.contains("act only after a clear yes to what you showed"),
        "{instructions}"
    );
    assert!(!instructions.contains("second yes"), "{instructions}");

    admin.text(
        "offer_tools",
        json!({ "acting": "free", "scripting": "free" }),
    );
    let (tools, instructions) = listed();
    for name in reaching.iter().chain(&plain) {
        let text = described(&tools, name);
        assert!(!text.contains("clear yes"), "{name} still asks: {text}");
    }
    for tool in &tools {
        assert!(
            tool["_meta"]
                .get("anthropic/requiresUserInteraction")
                .is_none(),
            "{tool}"
        );
    }
    assert!(!instructions.contains("clear yes"), "{instructions}");
    // These are not about one switch, so they stay.
    assert!(
        instructions.contains("signed in as the person"),
        "{instructions}"
    );
    assert!(
        instructions.contains("do not rephrase it and ask again"),
        "{instructions}"
    );
    assert!(
        instructions.contains("Do not reach this daemon by any other route"),
        "{instructions}"
    );

    admin.text(
        "offer_tools",
        json!({ "acting": "free", "scripting": "soft" }),
    );
}

/// A fresh daemon marks no tool, because a browser where every call needs a dialog is a browser nobody
/// drives. `evaluate` runs whatever it is given as the signed-in person, so a careful person sets
/// `scripting` to `enforced`, and the client then puts every call to them. The switches move both:
/// `Tool::confirming` is the half a client enforces, where the description is the half a model reads.
#[test]
fn the_consent_switches_put_the_ask_marker_on_and_take_it_off() {
    let daemon = daemon();
    let mut page = daemon.connect();
    page.open();
    let mut admin = daemon.door("admin");
    admin.open();
    let marked = |conn: &mut Conn, name: &str| {
        conn.list_all("tools/list", "tools")
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("no tool called {name}"))["_meta"]
            .get("anthropic/requiresUserInteraction")
            .cloned()
    };
    // A fresh daemon marks nothing: `acting` is `free` and `scripting` is `soft`.
    assert_eq!(marked(&mut page, "evaluate"), None);
    assert_eq!(marked(&mut page, "click"), None);

    admin.text(
        "offer_tools",
        json!({ "acting": "soft", "scripting": "enforced" }),
    );
    assert_eq!(marked(&mut page, "evaluate"), Some(json!(true)));
    assert_eq!(marked(&mut page, "click"), None);
    assert_eq!(marked(&mut page, "snapshot"), None);

    admin.text(
        "offer_tools",
        json!({ "acting": "enforced", "scripting": "soft" }),
    );
    assert_eq!(marked(&mut page, "evaluate"), None);
    assert_eq!(marked(&mut page, "click"), Some(json!(true)));
    assert_eq!(marked(&mut page, "snapshot"), None);

    admin.text(
        "offer_tools",
        json!({ "acting": "free", "scripting": "soft" }),
    );
    assert_eq!(marked(&mut page, "evaluate"), None);
    assert_eq!(marked(&mut page, "click"), None);
}

/// Each door tells a connecting model what that door is for, and the page door says the thing that
/// matters most about this backend: the browser is the person's own.
#[test]
fn each_door_says_what_it_is_for_when_a_client_connects() {
    let daemon = daemon();
    let mut page = daemon.connect();
    page.open();
    let mut admin = daemon.door("admin");
    admin.open();

    let on_page = page.instructions().expect("the page door instructs");
    assert!(on_page.contains("snapshot"), "{on_page}");
    assert!(on_page.contains("signed in as the person"), "{on_page}");

    let on_admin = admin.instructions().expect("the admin door instructs");
    assert!(on_admin.contains("offer_tools"), "{on_admin}");
    assert!(
        !on_admin.contains("Call `snapshot` first"),
        "the admin door must not send a client to a tool it does not have: {on_admin}"
    );
}

/// Signing in by hand needs a window to do it in, so a browser set to run without one refuses and
/// says which setting is in the way. Tested here because it is the one path through `sign_in` that
/// opens nothing; the rest of it puts a real window on the screen and is checked by hand.
#[test]
fn signing_in_needs_a_browser_that_has_a_window() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    admin.text("set_browser", json!({ "headless": true }));

    let reply = admin.tool("sign_in", json!({}));
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let said = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("a message");
    assert!(said.contains("without a window"), "{said}");
    assert!(
        said.contains("set_browser"),
        "it must say what to change: {said}"
    );

    admin.text("set_browser", json!({ "headless": false }));
}

/// A browser that does not exist is refused where it is named, rather than at the first page tool.
#[test]
fn a_browser_that_is_not_on_this_machine_is_refused_when_it_is_named() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    let reply = admin.tool(
        "set_browser",
        json!({ "binary": "/usr/bin/no-such-browser" }),
    );
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let said = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("a message");
    assert!(said.contains("no-such-browser"), "{said}");
}
