//! The tests that drive a real Chrome, because that is the only thing that proves this backend works.
//!
//! Everything here goes the whole way: the daemon starts a browser, the WebSocket handshake completes,
//! commands and events cross it, a page is read from Chrome's accessibility tree, and a click is a real
//! mouse event that a page's own handler sees. A test that stopped short of the browser could not tell
//! a working snapshot from one that renders an empty tree.
//!
//! They are skipped, loudly, on a machine with no Chrome. This whole backend needs one, so a machine
//! without it cannot run these; failing there would say the code is broken when what is missing is a
//! browser. `tests/daemon.rs` covers everything that can be proved without one.

mod common;

use mcp::json;
use mcp::testing::Conn;

use common::daemon;

/// A page with one of everything these tests act on: a heading, a field, a dropdown, and a button
/// whose handler changes the page, so a click that did nothing is visible as a click that did nothing.
const PAGE: &str = "data:text/html,<title>Roof</title><h1>Roof plan</h1>\
<form><label>Email <input name=email></label>\
<label>Country <select><option>NO</option><option>DE</option></select></label>\
<button onclick='document.querySelector(\"h1\").textContent=\"Sent to \"+\
document.querySelector(\"input\").value;return false'>Send</button></form>\
<script>console.warn('careful')</script>";

/// A profile directory this test alone uses.
///
/// Chrome allows one process per profile and refuses to start a second, so tests that run at the same
/// time cannot share one. That refusal is the same one a person meets when their own Chrome already
/// has the profile open, and `chrome.rs` explains it in those words.
fn profile(which: &str) -> String {
    std::env::temp_dir()
        .join(format!("mcp-browser-live-{}-{which}", std::process::id()))
        .display()
        .to_string()
}

/// Whether this machine has a browser to drive.
fn have_chrome() -> bool {
    ["google-chrome", "chromium", "google-chrome-canary"]
        .iter()
        .any(|name| std::path::Path::new("/usr/bin").join(name).exists())
}

/// What a tool answered, as the JSON it returned.
fn answer(conn: &mut Conn, name: &str, args: mcp::Value) -> mcp::Value {
    let reply = conn.tool(name, args);
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{name} answered nothing: {reply}"));
    assert_eq!(reply["result"]["isError"], false, "{name} failed: {text}");
    serde_json::from_str(text).unwrap_or_else(|_| json!({ "text": text }))
}

/// The handle the snapshot gave the first thing of a kind, such as `- textbox`.
fn handle(page: &str, kind: &str) -> String {
    page.lines()
        .find(|line| line.trim_start().starts_with(kind))
        .and_then(|line| line.split("[ref=").nth(1))
        .and_then(|rest| rest.split(']').next())
        .unwrap_or_else(|| panic!("no {kind} in:\n{page}"))
        .to_owned()
}

/// The whole of it: start a browser, read a page, fill it in, click, and see what changed.
///
/// One test rather than six, because each one costs a cold Chrome start. What it asserts is six
/// separate requirements, and each failure names which.
#[test]
fn a_page_can_be_read_filled_in_and_clicked() {
    if !have_chrome() {
        eprintln!("skipped: no Chrome on this machine, and this backend drives one");
        return;
    }
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    // No window during a test run. The default shows one wherever there is a display, which is right
    // for a person and wrong here.
    admin.text(
        "set_browser",
        json!({ "headless": true, "profile": profile("A") }),
    );

    let mut page = daemon.connect();
    page.open();

    // Opening a page answers with the page, so a caller needs no second call to see where it landed.
    let opened = answer(&mut page, "navigate", json!({ "url": PAGE }));
    assert_eq!(opened["title"], "Roof", "{opened}");
    let written = opened["page"].as_str().expect("the page").to_owned();
    assert!(written.contains(r#"- heading "Roof plan""#), "{written}");
    assert!(written.contains(r#"- textbox "Email""#), "{written}");
    // The time is the local wall clock with its offset, like every other time in this workspace.
    let now = opened["now"].as_str().expect("the clock");
    assert!(!now.ends_with('Z'), "{now}");

    // Filling a field and choosing an option both show up in the page that comes back.
    let box_ref = handle(&written, "- textbox");
    let filled = answer(
        &mut page,
        "type",
        json!({ "ref": box_ref, "text": "ada@example.org" }),
    );
    let written = filled["page"].as_str().expect("the page").to_owned();
    assert!(
        written.contains(r#"[value="ada@example.org"]"#),
        "{written}"
    );

    let drop_ref = handle(&written, "- combobox");
    let chosen = answer(
        &mut page,
        "select_option",
        json!({ "ref": drop_ref, "values": ["DE"] }),
    );
    assert_eq!(chosen["did"], "Chose DE.", "{chosen}");

    // The click is a real mouse event, so the page's own handler runs and the heading changes. A
    // click that only looked like one would leave the heading as it was.
    let button = handle(chosen["page"].as_str().expect("the page"), "- button");
    let clicked = answer(&mut page, "click", json!({ "ref": button }));
    let written = clicked["page"].as_str().expect("the page").to_owned();
    assert!(
        written.contains(r#"- heading "Sent to ada@example.org""#),
        "the click never reached the page:\n{written}"
    );

    // What the page printed is kept, and asking for problems gives the warning without the noise.
    let said = answer(
        &mut page,
        "console_messages",
        json!({ "level": "problems" }),
    );
    assert_eq!(said["count"], 1, "{said}");
    assert_eq!(said["messages"][0]["text"], "careful", "{said}");

    // A picture goes to disk and the path comes back, because an image in a reply is bytes a model
    // cannot act on.
    let picture = answer(&mut page, "screenshot", json!({}));
    let path = picture["path"].as_str().expect("a path");
    assert!(std::path::Path::new(path).exists(), "no file at {path}");
    assert!(picture["bytes"].as_i64().unwrap_or(0) > 1000, "{picture}");

    admin.text("stop_browser", json!({}));
}

/// A handle from a page that has gone must say so, rather than act on whatever is at that spot now.
///
/// This is the failure that makes browser automation dangerous rather than merely flaky: the click
/// lands, on something else, and nothing reports a problem.
#[test]
fn a_handle_the_page_no_longer_has_is_refused() {
    if !have_chrome() {
        eprintln!("skipped: no Chrome on this machine, and this backend drives one");
        return;
    }
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    admin.text(
        "set_browser",
        json!({ "headless": true, "profile": profile("B") }),
    );

    let mut page = daemon.connect();
    page.open();
    answer(&mut page, "navigate", json!({ "url": PAGE }));

    let reply = page.tool("click", json!({ "ref": "e99" }));
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let said = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("a message");
    assert!(said.contains("e99"), "{said}");
    assert!(said.contains("snapshot"), "it must say what to do: {said}");

    admin.text("stop_browser", json!({}));
}

/// Waiting for something that never happens fails with what was missing, not with a bare timeout.
#[test]
fn waiting_for_what_never_arrives_says_what_was_missing() {
    if !have_chrome() {
        eprintln!("skipped: no Chrome on this machine, and this backend drives one");
        return;
    }
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    admin.text(
        "set_browser",
        json!({ "headless": true, "profile": profile("C") }),
    );

    let mut page = daemon.connect();
    page.open();
    answer(&mut page, "navigate", json!({ "url": PAGE }));

    let reply = page.tool("wait_for", json!({ "text": "never here", "seconds": 1 }));
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let said = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("a message");
    assert!(said.contains("never here"), "{said}");

    admin.text("stop_browser", json!({}));
}

/// A browser left running by a daemon that was killed outright must not stop the next daemon.
///
/// This is the failure that would otherwise happen every time: a daemon killed with a signal runs no
/// destructor, so its Chrome stays up holding the profile, and Chrome allows one process per profile.
/// The next launch would meet its own leftovers and refuse. The test makes the orphan the same way
/// the real case does, by killing the daemon rather than stopping it.
#[test]
fn a_browser_left_by_a_killed_daemon_does_not_block_the_next_one() {
    if !have_chrome() {
        eprintln!("skipped: no Chrome on this machine, and this backend drives one");
        return;
    }
    let shared = profile("orphan");

    {
        let daemon = daemon();
        let mut admin = daemon.door("admin");
        admin.open();
        admin.text(
            "set_browser",
            json!({ "headless": true, "profile": shared }),
        );
        let mut page = daemon.connect();
        page.open();
        // Starts the browser, which is what makes the orphan when this daemon goes.
        answer(&mut page, "navigate", json!({ "url": PAGE }));
        // `Daemon` kills its child with a signal on the way out, which is the case being tested.
    }

    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    admin.text(
        "set_browser",
        json!({ "headless": true, "profile": shared }),
    );
    let mut page = daemon.connect();
    page.open();

    let opened = answer(&mut page, "navigate", json!({ "url": PAGE }));
    assert_eq!(
        opened["title"], "Roof",
        "the second daemon could not use the profile the first one left: {opened}"
    );

    admin.text("stop_browser", json!({}));
}
