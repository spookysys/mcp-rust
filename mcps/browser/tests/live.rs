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
document.querySelector(\"input\").value;return false'>Send</button>\
<label>Photo <input type=file name=photo onchange='document.querySelector(\"h1\").textContent=\
\"Got \"+this.files[0].name'></label></form>\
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

    // A file reaches the page through the chooser its file input opens, with the window of the
    // operating system never shown. The page's `change` handler runs, as it would for a person.
    let photo = std::env::temp_dir().join(format!("mcp-browser-live-{}.txt", std::process::id()));
    std::fs::write(&photo, "not a photo").expect("a file to upload");
    let chooser = written
        .lines()
        .find(|line| line.contains("Photo"))
        .and_then(|line| line.split("[ref=").nth(1))
        .and_then(|rest| rest.split(']').next())
        .unwrap_or_else(|| panic!("no file input in:\n{written}"))
        .to_owned();
    let uploaded = answer(
        &mut page,
        "upload",
        json!({ "ref": chooser, "paths": [photo.display().to_string()] }),
    );
    let _ = std::fs::remove_file(&photo);
    let written = uploaded["page"].as_str().expect("the page").to_owned();
    assert!(
        written.contains(&format!(
            r#"- heading "Got mcp-browser-live-{}.txt""#,
            std::process::id()
        )),
        "the file never reached the page: {}\n{written}",
        uploaded["did"]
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

/// A sign-in window holds the browser's profile and nothing else, so an app keeps working while a
/// person signs in, and only the browser refuses.
///
/// This was broken once: the check sat in front of every tool, so an agent that worked in an app was
/// stopped by another agent's sign-in in the browser. The sign-in window here is a script that only
/// sleeps, so the test opens no window on the desktop of the person who runs it.
#[test]
fn a_sign_in_window_blocks_the_browser_and_not_the_apps() {
    if !have_chrome() {
        eprintln!("skipped: no Chrome on this machine, and this backend drives one");
        return;
    }
    let held = profile("held");
    std::fs::create_dir_all(&held).expect("the profile");
    let window = std::path::Path::new(&held).join("sign-in-window");
    std::fs::write(&window, "#!/bin/sh\nexec sleep 60\n").expect("the script");
    std::fs::set_permissions(&window, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("the script's mode");

    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    admin.text(
        "set_browser",
        json!({ "headless": false, "binary": window, "profile": held }),
    );
    let chrome = std::fs::read_to_string(std::path::Path::new("/usr/bin/google-chrome"))
        .map(|_| "/usr/bin/google-chrome")
        .unwrap_or("/usr/bin/google-chrome-canary");
    admin.text(
        "set_app",
        json!({ "name": "twin", "binary": chrome, "profile": profile("twin-held"), "headless": true }),
    );

    let mut page = daemon.connect();
    page.open();
    answer(&mut page, "sign_in", json!({}));

    let started = answer(
        &mut page,
        "apps",
        json!({ "action": "launch", "app": "twin" }),
    );
    assert_eq!(started["apps"][0]["running"], true, "{started}");
    let listed = answer(&mut page, "tabs", json!({}));
    let in_app = listed["tabs"][0]["tab"]
        .as_str()
        .unwrap_or_else(|| panic!("the app's tab must be listed: {listed}"))
        .to_owned();
    let read = answer(&mut page, "snapshot", json!({ "tab": in_app }));
    assert_eq!(read["tab"], in_app, "{read}");

    let refused = page.tool("tabs", json!({ "action": "open" }));
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    let text = refused["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("sign-in window"), "{text}");

    // Closes the sign-in window too, so no sleeping script outlives the test. The settings file is
    // shared with the tests that run after this one, so the real browser goes back into it.
    admin.text("stop_browser", json!({}));
    admin.text("set_browser", json!({ "headless": true, "binary": chrome }));
    admin.text("remove_app", json!({ "name": "twin" }));
}

/// A handle whose element has been replaced fails at once and says the page redrew.
///
/// This is the silent one. A page that redraws replaces its nodes, Chrome still resolves the old one,
/// and a click on it does nothing at all while reporting success. The element here is removed and put
/// back identical, which is what a redraw looks like from outside, so the handle still resolves and
/// only `isConnected` tells the difference.
#[test]
fn a_handle_whose_element_was_replaced_fails_instead_of_doing_nothing() {
    if !have_chrome() {
        eprintln!("skipped: no Chrome on this machine, and this backend drives one");
        return;
    }
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    admin.text(
        "set_browser",
        json!({ "headless": true, "profile": profile("stale") }),
    );

    let mut page = daemon.connect();
    page.open();
    let opened = answer(&mut page, "navigate", json!({ "url": PAGE }));
    let button = handle(opened["page"].as_str().expect("the page"), "- button");

    // Replace the button with an identical one, the way a redraw does.
    answer(
        &mut page,
        "evaluate",
        json!({
            "script": "(() => { const b = document.querySelector('button');                        b.replaceWith(b.cloneNode(true)); return 'redrawn' })()"
        }),
    );

    let reply = page.tool("click", json!({ "ref": button }));
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let said = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("a message");
    assert!(said.contains("no longer on the page"), "{said}");
    assert!(said.contains("snapshot"), "it must say what to do: {said}");

    admin.text("stop_browser", json!({}));
}

/// A web server on a port of its own, so the tests can drive real HTTP.
///
/// A `data:` URL cannot exercise half of what this backend reports: it makes no requests, so there is
/// nothing for `network_requests` to show, and it is one page, so there is nowhere to go back to. Forty
/// lines of `TcpListener` buy both, and they run in this process, so a test never depends on a network.
mod site {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};

    /// The first page: a link to the second, a form, a button that opens a dialog, and an image that
    /// is not there, so there is a failed request to report.
    const FIRST: &str = "<title>First</title><h1>The first page</h1>\
<img src='/missing.png'>\
<form><label>Name <input name=name></label><label>Town <input name=town></label></form>\
<button onclick='alert(\"Are you sure?\")'>Ask</button>\
<a href='/second'>Go to the second page</a>\
<iframe src='/inner' title='The inner page'></iframe>\
<iframe id=other title='The other site'></iframe>\
<script>other.src = 'http://localhost:' + location.port + '/other'</script>\
<p id=slow></p>\
<script>setTimeout(() => document.getElementById('slow').textContent = 'Ready now', 300)</script>";

    const SECOND: &str = "<title>Second</title><h1>The second page</h1>";

    /// What the first page puts in an iframe. A console that keeps its real content in a frame is
    /// ordinary - Cockpit is one - and a snapshot that stops at the frame shows none of it.
    const INNER: &str = "<title>Inner</title><h2>Inside the frame</h2>\
<button onclick='this.textContent=\"Pressed in the frame\"'>Inner button</button>";

    /// What the first page puts in an iframe from another site. The page is on `127.0.0.1` and this
    /// frame on `localhost`, which Chrome counts as two sites, so it runs the frame in a process of
    /// its own. Cookie banners, payment fields, and embedded forms are frames like this one.
    const OTHER: &str = "<title>Other</title><h2>Inside the other site</h2>\
<button onclick='this.textContent=\"Pressed in the other site\"'>Other button</button>\
<label>Attachment <input type=file onchange='this.labels[0].firstChild.textContent=\
\"Attached \"+this.files[0].name'></label>\
<button onclick='this.textContent=confirm(\"From the other site\")?\"Confirmed\":\"Refused\"'>\
Other ask</button>\
<iframe id=third title='The third site'></iframe>\
<script>third.src = 'http://127.0.0.2:' + location.port + '/third'</script>";

    /// What the frame from another site puts in a frame from a third site, on `127.0.0.2`. Chrome
    /// runs it in a process of its own too, one more level down.
    const THIRD: &str = "<title>Third</title><h2>Inside the third site</h2>";

    /// Start the server and answer with the address to open.
    ///
    /// It also answers on `127.0.0.2` at the same port, which Chrome counts as a third site.
    pub fn start() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let port = listener.local_addr().expect("the address").port();
        let third = TcpListener::bind(("127.0.0.2", port)).expect("the same port on 127.0.0.2");
        for listener in [listener, third] {
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    std::thread::spawn(move || answer(stream));
                }
            });
        }
        format!("http://127.0.0.1:{port}")
    }

    fn answer(mut stream: TcpStream) {
        let mut line = String::new();
        if BufReader::new(&stream).read_line(&mut line).is_err() {
            return;
        }
        let path = line.split_whitespace().nth(1).unwrap_or("/");
        let (status, body) = match path {
            "/second" => ("200 OK", SECOND),
            "/inner" => ("200 OK", INNER),
            "/other" => ("200 OK", OTHER),
            "/third" => ("200 OK", THIRD),
            // Asked for by the image on the first page, and refused, so there is one request that
            // failed and one that did not.
            "/missing.png" => ("404 Not Found", ""),
            _ => ("200 OK", FIRST),
        };
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(reply.as_bytes());
    }
}

/// The tools a `data:` URL cannot reach: real requests, a second page, a form, a key, and a dialog.
///
/// One test again, because each one costs a cold Chrome start. Each assertion names the requirement it
/// is about, so a failure says which of them broke.
#[test]
fn the_tools_that_need_a_real_site_work_against_one() {
    if !have_chrome() {
        eprintln!("skipped: no Chrome on this machine, and this backend drives one");
        return;
    }
    let at = site::start();
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    admin.text(
        "set_browser",
        json!({ "headless": true, "profile": profile("site") }),
    );

    let mut page = daemon.connect();
    page.open();
    let opened = answer(&mut page, "navigate", json!({ "url": at.clone() }));
    assert_eq!(opened["title"], "First", "{opened}");

    // What is inside an iframe is part of the page. Chrome answers for one frame at a time, so a
    // snapshot that asked once showed the frame as a single line with nothing under it, and every
    // page that keeps its content in a frame read as empty.
    let framed = opened["page"].as_str().expect("the page");
    assert!(
        framed.contains("Inside the frame"),
        "the iframe's content is missing from the snapshot:\n{framed}"
    );
    assert!(
        framed.contains(r#"- button "Inner button""#),
        "an element inside a frame needs a handle like any other:\n{framed}"
    );
    assert!(
        framed.contains(r#"- button "Other button""#),
        "a frame from another site is missing from the snapshot:\n{framed}"
    );
    // A click in a frame lands on the frame's button. The button's place comes in the frame's own
    // terms, so a click that was not moved by where the iframe sits would hit the page around it.
    let pressed = answer(
        &mut page,
        "click",
        json!({ "ref": handle(framed, r#"- button "Inner button""#) }),
    );
    assert!(
        pressed["page"]
            .as_str()
            .unwrap_or("")
            .contains("Pressed in the frame"),
        "a click in a frame did not reach its button:\n{pressed}"
    );
    let framed = pressed["page"].as_str().expect("the page");

    // A click inside it lands on its button. Chrome gives the button's place in the frame's own terms,
    // so a click that was not moved by where the iframe sits would hit the page around it.
    let pressed = answer(
        &mut page,
        "click",
        json!({ "ref": handle(framed, r#"- button "Other button""#) }),
    );
    assert!(
        pressed["page"]
            .as_str()
            .unwrap_or("")
            .contains("Pressed in the other site"),
        "a click in a frame from another site did not reach its button:\n{pressed}"
    );
    let framed = pressed["page"].as_str().expect("the page");

    // A frame from another site can hold one from a third site, and that one is read too.
    assert!(
        framed.contains("Inside the third site"),
        "a frame from a third site inside one from another site is missing:\n{framed}"
    );

    // A file chooser in a frame from another site opens in that frame's process, and the file
    // still reaches its input.
    let file = std::env::temp_dir().join(format!("mcp-browser-frame-{}.txt", std::process::id()));
    std::fs::write(&file, "attached").expect("a file to upload");
    let attached = answer(
        &mut page,
        "upload",
        json!({ "ref": handle(framed, "- button \"Attachment"), "paths": [file.display().to_string()] }),
    );
    let _ = std::fs::remove_file(&file);
    assert!(
        attached["page"].as_str().unwrap_or("").contains(&format!(
            "Attached mcp-browser-frame-{}.txt",
            std::process::id()
        )),
        "a file never reached the input in a frame from another site: {}\n{attached}",
        attached["did"]
    );

    // A dialog from a frame from another site is reported, and the answer goes back to that frame.
    let asked = answer(
        &mut page,
        "click",
        json!({ "ref": handle(attached["page"].as_str().expect("the page"), r#"- button "Other ask""#) }),
    );
    assert_eq!(asked["dialog"]["message"], "From the other site", "{asked}");
    answer(&mut page, "handle_dialog", json!({ "accept": true }));
    let after = answer(&mut page, "snapshot", json!({}));
    assert!(
        after["page"]
            .as_str()
            .unwrap_or("")
            .contains(r#"- button "Confirmed""#),
        "the answer never reached the frame that asked:\n{after}"
    );

    // `wait_for` returns when the text arrives, rather than after the whole wait.
    let waited = answer(
        &mut page,
        "wait_for",
        json!({ "text": "Ready now", "seconds": 10 }),
    );
    assert!(
        waited["page"].as_str().unwrap_or("").contains("Ready now"),
        "{waited}"
    );

    // Real requests, with the one that failed marked as such. This is what a `data:` page cannot show.
    let all = answer(&mut page, "network_requests", json!({}));
    let asked: Vec<String> = all["requests"]
        .as_array()
        .expect("the requests")
        .iter()
        .filter_map(|request| request["url"].as_str().map(str::to_owned))
        .collect();
    // The page's own document request, which is the one a person means first by "what did this page
    // ask for". Chrome sends it before it says the frame has navigated, so it is the request that a
    // reset done at the wrong moment throws away.
    assert!(
        asked.iter().any(|url| url.trim_end_matches('/') == at),
        "the page's own request is missing, so only what it went on to ask for was kept: {asked:?}"
    );
    assert!(
        asked.iter().any(|url| url.ends_with("/missing.png")),
        "{asked:?}"
    );
    let bad = answer(
        &mut page,
        "network_requests",
        json!({ "problems_only": true }),
    );
    assert_eq!(bad["count"], 1, "only the missing image failed: {bad}");
    assert!(
        bad["requests"][0]["url"]
            .as_str()
            .unwrap_or("")
            .ends_with("/missing.png"),
        "{bad}"
    );

    // Two fields in one call, and the values show up in the page that comes back.
    let written = waited["page"].as_str().expect("the page").to_owned();
    let name = handle(&written, "- textbox \"Name\"");
    let town = handle(&written, "- textbox \"Town\"");
    let filled = answer(
        &mut page,
        "fill_form",
        json!({ "fields": [
            { "ref": name, "value": "Ada" },
            { "ref": town, "value": "Oslo" },
        ] }),
    );
    let written = filled["page"].as_str().expect("the page").to_owned();
    assert!(written.contains(r#"[value="Ada"]"#), "{written}");
    assert!(written.contains(r#"[value="Oslo"]"#), "{written}");

    // A dialog blocks the page, so the answer has to say so instead of waiting on a page that cannot
    // reply. Then `handle_dialog` lets it go.
    let asker = handle(&written, "- button");
    let blocked = answer(&mut page, "click", json!({ "ref": asker }));
    assert_eq!(
        blocked["dialog"]["message"], "Are you sure?",
        "a click that opened a dialog must say so: {blocked}"
    );
    let answered = answer(&mut page, "handle_dialog", json!({ "accept": true }));
    assert!(
        answered["did"]
            .as_str()
            .unwrap_or("")
            .contains("Are you sure?"),
        "{answered}"
    );

    // A second page, and back again. `navigate_back` needs somewhere to go back to, which is why this
    // test has two pages and the other one has none.
    let link = handle(answered["page"].as_str().expect("the page"), "- link");
    let second = answer(&mut page, "click", json!({ "ref": link }));
    assert_eq!(second["title"], "Second", "{second}");
    let back = answer(&mut page, "navigate_back", json!({}));
    assert_eq!(back["title"], "First", "{back}");

    // A key that types a character reaches the field that has the focus. `type` leaves the focus in
    // the box it filled, so the exclamation mark lands on the end of what is there.
    let written = back["page"].as_str().expect("the page").to_owned();
    let name = handle(&written, "- textbox \"Name\"");
    answer(&mut page, "type", json!({ "ref": name, "text": "Ada" }));
    let typed = answer(&mut page, "press_key", json!({ "key": "!" }));
    assert!(
        typed["page"]
            .as_str()
            .unwrap_or("")
            .contains(r#"[value="Ada!"]"#),
        "the key never reached the field: {typed}"
    );

    // A script can be run on one element, where `this` is that element.
    let name = handle(
        typed["page"].as_str().expect("the page"),
        "- textbox \"Name\"",
    );
    let read = answer(
        &mut page,
        "evaluate",
        json!({ "script": "function () { return this.value }", "ref": name }),
    );
    assert_eq!(read["result"], "Ada!", "{read}");

    // Resizing changes what the page itself measures, which is the point of it.
    answer(&mut page, "resize", json!({ "width": 800, "height": 600 }));
    let measured = answer(&mut page, "evaluate", json!({ "script": "innerWidth" }));
    assert_eq!(measured["result"], 800, "{measured}");

    // Tabs: a second one, named, is its own page with its own handles, and the first goes on
    // answering by its id. That is what lets two agents share one browser. A call that names no tab
    // while two are open is refused, because guessing would put one agent's click into the other's
    // page.
    let before: Vec<String> = answer(&mut page, "tabs", json!({}))["tabs"]
        .as_array()
        .expect("the tabs")
        .iter()
        .map(|tab| tab["tab"].as_str().expect("an id").to_owned())
        .collect();
    assert_eq!(before.len(), 1, "one tab to start with");
    let first = before[0].clone();

    let opened = answer(
        &mut page,
        "tabs",
        json!({ "action": "open", "url": format!("{at}/second"), "name": "mine" }),
    );
    assert_eq!(opened["tabs"].as_array().map(Vec::len), Some(2), "{opened}");
    let second = opened["opened"]
        .as_str()
        .expect("the new tab's id")
        .to_owned();
    assert!(
        opened["tabs"]
            .as_array()
            .expect("the tabs")
            .iter()
            .any(|tab| tab["tab"] == second.as_str() && tab["name"] == "mine"),
        "the listing must show the name the tab was opened under: {opened}"
    );

    let refused = page.tool("snapshot", json!({}));
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(
        refused["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("mine"),
        "the refusal must list the tabs by name: {refused}"
    );
    let taken = page.tool("tabs", json!({ "action": "open", "name": "mine" }));
    assert_eq!(
        taken["result"]["isError"], true,
        "one tab per name: {taken}"
    );

    let by_name = answer(&mut page, "snapshot", json!({ "tab": "mine" }));
    assert_eq!(by_name["title"], "Second", "{by_name}");
    assert_eq!(by_name["tab"], second, "{by_name}");
    let by_id = answer(&mut page, "snapshot", json!({ "tab": first }));
    assert_eq!(by_id["title"], "First", "{by_id}");

    // A handle belongs to the tab it was read from, so a snapshot of one tab must not lose the
    // handles of the other: the field named before the second tab's snapshot still types.
    let name = handle(
        by_id["page"].as_str().expect("the page"),
        "- textbox \"Name\"",
    );
    answer(&mut page, "snapshot", json!({ "tab": "mine" }));
    let typed = answer(
        &mut page,
        "type",
        json!({ "tab": first, "ref": name, "text": "Grace" }),
    );
    assert!(
        typed["page"]
            .as_str()
            .unwrap_or("")
            .contains(r#"[value="Grace"]"#),
        "a snapshot of another tab invalidated this tab's handles: {typed}"
    );

    let closed = answer(
        &mut page,
        "tabs",
        json!({ "action": "close", "tab": "mine" }),
    );
    assert_eq!(closed["closed"], second, "{closed}");
    assert_eq!(closed["tabs"].as_array().map(Vec::len), Some(1), "{closed}");
    assert_eq!(
        closed["tabs"][0]["tab"], first,
        "the tab that was closed is the one that was named: {closed}"
    );
    let gone = page.tool("snapshot", json!({ "tab": "mine" }));
    assert_eq!(
        gone["result"]["isError"], true,
        "a closed tab must say so: {gone}"
    );

    // With one tab left, a call that names none goes there.
    let still = answer(&mut page, "snapshot", json!({}));
    assert_eq!(still["title"], "First", "{still}");

    // An app beside the browser. A second Chrome on a profile of its own stands in for an Electron
    // app: it is started by name, its windows are tabs under that name, and a tool reaches one by
    // id while the browser's tab stays where it was. Quitting it leaves the browser alone.
    let chrome = std::fs::read_to_string(std::path::Path::new("/usr/bin/google-chrome"))
        .map(|_| "/usr/bin/google-chrome")
        .unwrap_or("/usr/bin/google-chrome-canary");
    admin.text(
        "set_app",
        json!({ "name": "twin", "binary": chrome, "profile": profile("twin"), "headless": true }),
    );
    let apps = answer(&mut page, "apps", json!({}));
    assert_eq!(apps["apps"][0]["app"], "twin", "{apps}");
    assert_eq!(apps["apps"][0]["running"], false, "{apps}");

    let started = answer(
        &mut page,
        "apps",
        json!({ "action": "launch", "app": "twin" }),
    );
    assert_eq!(started["apps"][0]["running"], true, "{started}");
    let both = answer(&mut page, "tabs", json!({}));
    let twins: Vec<&mcp::Value> = both["tabs"]
        .as_array()
        .expect("the tabs")
        .iter()
        .filter(|tab| tab["app"] == "twin")
        .collect();
    assert_eq!(
        twins.len(),
        1,
        "the app's window must be listed under its name: {both}"
    );
    assert!(
        both["tabs"]
            .as_array()
            .expect("the tabs")
            .iter()
            .any(|tab| tab["app"] == "browser" && tab["tab"] == first.as_str()),
        "the browser's tab must still be listed: {both}"
    );
    let in_app = twins[0]["tab"].as_str().expect("an id").to_owned();
    let read = answer(&mut page, "snapshot", json!({ "tab": in_app }));
    assert_eq!(
        read["tab"], in_app,
        "the snapshot must come from the app's tab: {read}"
    );
    let mine = answer(&mut page, "snapshot", json!({ "tab": first }));
    assert_eq!(mine["title"], "First", "{mine}");

    let stopped = answer(
        &mut page,
        "apps",
        json!({ "action": "quit", "app": "twin" }),
    );
    assert_eq!(stopped["apps"][0]["running"], false, "{stopped}");
    let left = answer(&mut page, "tabs", json!({}));
    assert_eq!(left["tabs"].as_array().map(Vec::len), Some(1), "{left}");
    admin.text("remove_app", json!({ "name": "twin" }));

    admin.text("stop_browser", json!({}));
}
