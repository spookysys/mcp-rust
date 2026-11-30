//! Doing something to an element: clicking it, filling it in, choosing from it.
//!
//! Between "the caller named `e7`" and "Chrome got a mouse click" there is work that Playwright would
//! otherwise do, and skipping it is what makes browser automation flaky. An element can be in the tree
//! and still not be clickable: it may be scrolled out of the window, have no size yet, be behind a
//! cookie banner, or be disabled. Clicking anyway sends the click to whatever is there instead, and the
//! test passes while the button was never pressed.
//!
//! So every action here goes the same way. Resolve the handle to the element Chrome still has, scroll
//! it into the window, and then ask the page itself whether the element is ready, over and over until
//! it is or until the wait runs out. Only then does the click go out, and it goes out as a real mouse
//! event at a real point, so a page listening for `mousedown` sees what it would see from a person.
//!
//! When the wait runs out, the answer says which of those things was wrong. "Something else is on top
//! of it: div" is a sentence a caller can act on; "click failed" is not.

use std::time::{Duration, Instant};

use mcp::{Value, json};

use crate::cdp::Tab;
use crate::snapshot::{Refs, Target};

/// How long to wait for an element to become ready before giving up.
///
/// Long enough for an animation to finish or a banner to close, short enough that a caller waiting on
/// a wrong handle finds out quickly.
const PATIENCE: Duration = Duration::from_secs(5);

/// What the page is asked about an element, in the page's own terms.
///
/// It runs there rather than here because only the page knows what is painted: `elementFromPoint` is
/// the browser's own answer to "what would a click at this spot hit", and nothing on this side can work
/// that out from the accessibility tree.
const READY: &str = r#"
function () {
    // A handle from a snapshot can outlive the element it named: a page that redraws replaces its
    // nodes, and Chrome still resolves the old one. Acting on it then does nothing at all, and the
    // caller is told it worked, which is the worst answer available.
    if (!this.isConnected) return { ready: false, gone: true, why: "it is no longer on the page" };
    const rect = this.getBoundingClientRect();
    if (!rect.width || !rect.height) return { ready: false, why: "it has no size on the page yet" };
    const style = getComputedStyle(this);
    if (style.visibility === "hidden" || style.display === "none")
        return { ready: false, why: "it is hidden" };
    if (this.disabled) return { ready: false, why: "it is disabled" };
    const x = rect.left + rect.width / 2, y = rect.top + rect.height / 2;
    if (x < 0 || y < 0 || x > innerWidth || y > innerHeight)
        return { ready: false, why: "it is outside the window even after scrolling to it" };
    const at = document.elementFromPoint(x, y);
    if (!at) return { ready: false, why: "nothing is painted where it is" };
    if (at !== this && !this.contains(at) && !at.contains(this))
        return { ready: false, why: "something else is on top of it: " + at.tagName.toLowerCase() };
    return { ready: true, x, y };
}"#;

/// Which element a handle names, or why it names none.
pub fn resolve(refs: &Refs, handle: &str) -> Result<Target, String> {
    refs.get(handle).cloned().ok_or_else(|| {
        if refs.is_empty() {
            format!("`{handle}` is not a handle from this page. Call `snapshot` first: handles come from a snapshot and last as long as the page does.")
        } else {
            format!(
                "`{handle}` is not on the current page. Take a `snapshot` again; the page has moved on since the one that named it."
            )
        }
    })
}

/// Get hold of the element in the page, so a function can run on it.
fn object(tab: &Tab, target: &Target) -> Result<String, String> {
    let resolved = tab
        .inside(
            target.frame.as_deref(),
            "DOM.resolveNode",
            json!({ "backendNodeId": target.backend_id }),
        )
        .map_err(|e| {
            format!(
                "{} \"{}\" is not on the page any more: {e}",
                target.role, target.name
            )
        })?;
    resolved
        .pointer("/object/objectId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            format!(
                "Chrome could not get hold of {} \"{}\"",
                target.role, target.name
            )
        })
}

/// Wait until the element can be clicked, and answer with where to click it.
fn ready(tab: &Tab, target: &Target, object_id: &str) -> Result<(f64, f64), String> {
    // Asked for once, before the waiting starts: an element below the fold is the ordinary case, not
    // something that will fix itself if we watch it.
    let _ = tab.inside(
        target.frame.as_deref(),
        "DOM.scrollIntoViewIfNeeded",
        json!({ "backendNodeId": target.backend_id }),
    );

    let deadline = Instant::now() + PATIENCE;
    let mut last = "it never became ready".to_owned();
    loop {
        let said = tab.inside(
            target.frame.as_deref(),
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "functionDeclaration": READY,
                "returnByValue": true,
            }),
        )?;
        let verdict = said.pointer("/result/value").unwrap_or(&Value::Null);
        if verdict.get("ready").and_then(Value::as_bool) == Some(true) {
            let at = |key: &str| verdict.get(key).and_then(Value::as_f64).unwrap_or(0.0);
            // The page answers in the terms of its own frame, and the mouse goes to the whole page.
            let (left, top) = tab.offset(target.frame.as_deref())?;
            return Ok((left + at("x"), top + at("y")));
        }
        // An element that has left the page will not come back, so waiting for it is waiting for
        // nothing. Say so at once, and say what to do about it.
        if verdict.get("gone").and_then(Value::as_bool) == Some(true) {
            return Err(format!(
                "{} \"{}\" is no longer on the page. The page has redrawn since the snapshot that \
                 named it, so take a `snapshot` again and use the handle from that.",
                target.role, target.name
            ));
        }
        if let Some(why) = verdict.get("why").and_then(Value::as_str) {
            last = why.to_owned();
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "{} \"{}\" could not be used after {} seconds: {last}",
                target.role,
                target.name,
                PATIENCE.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Move the pointer over an element, and answer with where it ended up.
pub fn hover(tab: &Tab, target: &Target) -> Result<(f64, f64), String> {
    let object_id = object(tab, target)?;
    let (x, y) = ready(tab, target, &object_id)?;
    tab.page(
        "Input.dispatchMouseEvent",
        json!({ "type": "mouseMoved", "x": x, "y": y, "button": "none" }),
    )?;
    Ok((x, y))
}

/// Click an element, as a person's mouse would.
///
/// The pointer moves there first. A page with a menu that opens on hover needs that move to have
/// happened, and a click that teleports is a click such a page never sees.
pub fn click(tab: &Tab, target: &Target, button: &str, times: i64) -> Result<(), String> {
    let (x, y) = hover(tab, target)?;
    let at = |kind: &str| {
        json!({
            "type": kind, "x": x, "y": y, "button": button,
            "clickCount": times, "buttons": if kind == "mousePressed" { 1 } else { 0 },
        })
    };
    tab.page("Input.dispatchMouseEvent", at("mousePressed"))?;
    tab.page("Input.dispatchMouseEvent", at("mouseReleased"))?;
    Ok(())
}

/// Give files to the file chooser that clicking an element opens.
///
/// A file input is rarely on the page for long: a chat app makes one when its "attach" button is
/// pressed and removes it after. So the caller names the thing to click, not the input. Chrome is
/// told to hold the chooser instead of opening the window of the operating system, the click goes
/// out, and the input behind the chooser is the one that gets the files. Chrome raises the `input`
/// and `change` events itself, as it does for a person's choice.
pub fn upload(tab: &Tab, target: &Target, paths: &[String]) -> Result<(), String> {
    tab.events.chooser_taken();
    tab.inside(
        target.frame.as_deref(),
        "Page.setInterceptFileChooserDialog",
        json!({ "enabled": true }),
    )?;
    let caught = click(tab, target, "left", 1).and_then(|_| {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(input) = tab.events.chooser() {
                return Ok(input);
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "{} \"{}\" opened no file chooser in {} seconds. Name the thing that opens the \
                     file window: a button such as \"Attach\" or \"Upload\", or the entry in the menu \
                     it opens.",
                    target.role,
                    target.name,
                    PATIENCE.as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    // Switched off again whatever happened, or every later click on such a button would hang the
    // page on a chooser nobody is going to answer.
    let _ = tab.inside(
        target.frame.as_deref(),
        "Page.setInterceptFileChooserDialog",
        json!({ "enabled": false }),
    );
    let input = caught?;
    tab.events.chooser_taken();
    tab.inside(
        target.frame.as_deref(),
        "DOM.setFileInputFiles",
        json!({ "backendNodeId": input, "files": paths }),
    )?;
    Ok(())
}

/// Put text into a field.
///
/// The field is emptied first unless the caller says otherwise, because "type the address" almost
/// always means the address should be what is in the box afterwards, not what is in it plus what was
/// there before.
pub fn fill(tab: &Tab, target: &Target, text: &str, keep: bool) -> Result<(), String> {
    let object_id = object(tab, target)?;
    ready(tab, target, &object_id)?;
    tab.inside(
        target.frame.as_deref(),
        "DOM.focus",
        json!({ "backendNodeId": target.backend_id }),
    )?;
    if !keep {
        // Select everything in the field, so the text about to arrive replaces it.
        tab.inside(
            target.frame.as_deref(),
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "functionDeclaration": "function () { if (this.select) this.select(); else if (this.isContentEditable) document.execCommand('selectAll'); }",
            }),
        )?;
    }
    // insertText rather than a key event for each character: it is one round trip instead of one per
    // letter, and it raises the `input` event that a page watching the field listens for. A page that
    // needs real key events has `press_key`.
    tab.page("Input.insertText", json!({ "text": text }))?;
    Ok(())
}

/// Choose options in a `select`.
///
/// Set through the page rather than by clicking, because a native dropdown is drawn by the operating
/// system and there is nothing on the page to click. The `change` event is raised by hand for the same
/// reason: setting `value` from script does not raise one, and every page listening for the choice is
/// listening for that.
pub fn choose(tab: &Tab, target: &Target, wanted: &[String]) -> Result<Vec<String>, String> {
    let object_id = object(tab, target)?;
    let said = tab.inside(
            target.frame.as_deref(),
        "Runtime.callFunctionOn",
        json!({
            "objectId": object_id,
            "returnByValue": true,
            "arguments": [{ "value": wanted }],
            "functionDeclaration": r#"
function (wanted) {
    if (this.tagName !== "SELECT") return { error: "this is a " + this.tagName.toLowerCase() + ", not a dropdown" };
    for (const option of this.options)
        option.selected = wanted.includes(option.value) || wanted.includes(option.label);
    this.dispatchEvent(new Event("input", { bubbles: true }));
    this.dispatchEvent(new Event("change", { bubbles: true }));
    // Read the answer back only now. A dropdown that takes one choice keeps one selected at all
    // times, so during the loop above it re-selects the old option the moment the new one is
    // deselected, and anything read there reports two.
    return {
        chosen: [...this.options].filter(o => o.selected).map(o => o.label),
        offered: [...this.options].map(o => o.label),
    };
}"#,
        }),
    )?;

    let verdict = said.pointer("/result/value").unwrap_or(&Value::Null);
    if let Some(problem) = verdict.get("error").and_then(Value::as_str) {
        return Err(problem.to_owned());
    }
    let list = |key: &str| {
        verdict
            .get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let chosen = list("chosen");
    if chosen.is_empty() {
        return Err(format!(
            "none of those are in this dropdown. It offers: {}",
            list("offered").join(", ")
        ));
    }
    Ok(chosen)
}

/// Press one key, with the modifiers a caller named.
///
/// A key is sent as `rawKeyDown` then `keyUp`, which is what a page's keyboard handlers listen for.
/// `Enter` in a form and `Escape` on a dialog both need this rather than `insertText`.
pub fn press(tab: &Tab, key: &str, modifiers: i64) -> Result<(), String> {
    let (code, text) = spelling(key);
    for kind in ["rawKeyDown", "keyUp"] {
        let mut event = json!({
            "type": kind,
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": virtual_key(key),
            "modifiers": modifiers,
        });
        // A key that types a character carries it, and the type changes with it: `keyDown` is the
        // event that produces text, and `rawKeyDown` is the one that does not.
        if kind == "rawKeyDown" && !text.is_empty() {
            event["type"] = json!("keyDown");
            event["text"] = json!(text);
        }
        tab.page("Input.dispatchKeyEvent", event)?;
    }
    Ok(())
}

/// The `code` a key reports, and the text it types, if any.
fn spelling(key: &str) -> (String, String) {
    match key {
        "Enter" => ("Enter".to_owned(), "\r".to_owned()),
        "Tab" => ("Tab".to_owned(), "\t".to_owned()),
        "Backspace" | "Delete" | "Escape" | "ArrowUp" | "ArrowDown" | "ArrowLeft"
        | "ArrowRight" | "Home" | "End" | "PageUp" | "PageDown" => (key.to_owned(), String::new()),
        " " => ("Space".to_owned(), " ".to_owned()),
        one if one.chars().count() == 1 => {
            let c = one.chars().next().unwrap_or(' ');
            let code = if c.is_ascii_alphabetic() {
                format!("Key{}", c.to_ascii_uppercase())
            } else if c.is_ascii_digit() {
                format!("Digit{c}")
            } else {
                String::new()
            };
            (code, one.to_owned())
        }
        other => (other.to_owned(), String::new()),
    }
}

/// The Windows virtual key code, which Chrome wants for the keys a page tests by number.
fn virtual_key(key: &str) -> i64 {
    match key {
        "Backspace" => 8,
        "Tab" => 9,
        "Enter" => 13,
        "Escape" => 27,
        " " => 32,
        "PageUp" => 33,
        "PageDown" => 34,
        "End" => 35,
        "Home" => 36,
        "ArrowLeft" => 37,
        "ArrowUp" => 38,
        "ArrowRight" => 39,
        "ArrowDown" => 40,
        "Delete" => 46,
        one if one.chars().count() == 1 => {
            let c = one.chars().next().unwrap_or(' ');
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase() as i64
            } else {
                0
            }
        }
        _ => 0,
    }
}
