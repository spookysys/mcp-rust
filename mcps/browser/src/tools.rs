//! What the two doors do. Each function reads its arguments, drives the browser, and answers.
//!
//! Every tool that changes the page answers with a fresh snapshot of what the page became. That is not
//! a convenience: a click can navigate, open a menu, or do nothing at all, and without the snapshot a
//! caller has to ask what happened before it can do anything else. It also keeps the handles current,
//! because the snapshot in the answer is the one whose handles the next call will use.
//!
//! Every tool on the page door takes a `tab`, and nothing here remembers one between calls. An agent
//! that opens a tab of its own and names it on each call shares the browser with any number of others,
//! and none of them can move another off its page.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mcp::{Ctx, Out, Value, json};
use net::Stamp;
use net::tz;

use crate::act;
use crate::cdp::Tab;
use crate::config;
use crate::snapshot;

/// How long to let a page settle before describing it.
///
/// A click that navigates leaves the old page up for a moment, and a snapshot taken then describes
/// the page the caller has just left. This is a limit, not a delay: a page that is ready answers at
/// once, and one that is still loading after this is described as it is rather than waited on for
/// ever, because a page that never finishes loading is common and is still worth reading.
const SETTLE: Duration = Duration::from_secs(5);

/// The most of the page, in bytes, that one answer carries: about ten thousand tokens. A caller who
/// needs a part beyond it uses `find`, or `depth` for a shorter outline.
const PAGE_LIMIT: usize = 40_000;

/// The tab a call is about, by the `tab` argument every page tool takes.
fn tab(ctx: &Ctx) -> Result<Arc<Tab>, String> {
    config::tab(ctx.opt_str("tab"))
}

// ---- reading the page -----------------------------------------------------------------------------

/// The page as a list of what is on it.
pub fn snapshot(ctx: &Ctx) -> Result<Out, String> {
    let depth = ctx
        .args
        .get("depth")
        .and_then(Value::as_u64)
        .map(|d| d as usize);
    described(&*tab(ctx)?, depth, None)
}

/// The parts of the page whose text matches.
pub fn find(ctx: &Ctx) -> Result<Out, String> {
    let wanted = ctx.str("text")?.to_lowercase();
    let tab = tab(ctx)?;
    let shot = snapshot::take(&tab, None)?;
    let hits: Vec<&str> = shot
        .text
        .lines()
        .filter(|line| line.to_lowercase().contains(&wanted))
        .collect();
    // The handles come from this snapshot, so they are the ones a click may use next.
    *tab.refs() = shot.refs;
    Ok(json!({
        "url": shot.url,
        "found": hits.len(),
        "matches": hits.join("\n"),
    })
    .into())
}

/// A picture of the page, written to disk.
pub fn screenshot(ctx: &Ctx) -> Result<Out, String> {
    let whole = ctx
        .args
        .get("full_page")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let directory = match ctx.opt_str("directory") {
        Some(given) => PathBuf::from(given),
        None => mcp::xdg::cache("browser")?,
    };

    let tab = tab(ctx)?;
    let shot = tab.page(
        "Page.captureScreenshot",
        json!({ "format": "png", "captureBeyondViewport": whole }),
    )?;
    let encoded = shot
        .get("data")
        .and_then(Value::as_str)
        .ok_or("Chrome took the screenshot but sent no image")?;
    let png = net::b64::decode(encoded)
        .map_err(|e| format!("Chrome's screenshot is not valid base64: {e}"))?;

    std::fs::create_dir_all(&directory)
        .map_err(|e| format!("cannot make {}: {e}", directory.display()))?;
    let now = Stamp::now();
    let path = directory.join(format!(
        "page-{:04}{:02}{:02}-{:02}{:02}{:02}.png",
        now.year, now.month, now.day, now.hour, now.minute, now.second
    ));
    std::fs::write(&path, &png).map_err(|e| format!("cannot write {}: {e}", path.display()))?;

    Ok(json!({
        "path": path.display().to_string(),
        "bytes": png.len(),
        // Said here because a caller that wanted to act on what it saw cannot: a picture has no
        // handles, and `snapshot` is where those come from.
        "note": "A picture cannot be clicked. Use `snapshot` for the handles that can.",
    })
    .into())
}

/// What the page printed, and what Chrome printed about it.
pub fn console_messages(ctx: &Ctx) -> Result<Out, String> {
    let only = ctx.opt_str("level").unwrap_or("all").to_lowercase();
    let lines: Vec<Value> = tab(ctx)?
        .events
        .console()
        .iter()
        .filter(|line| match only.as_str() {
            "all" => true,
            // "problems" is the question people actually have, and it is two levels, not one.
            "problems" => matches!(line.level.as_str(), "error" | "warning" | "assert"),
            wanted => line.level == wanted,
        })
        .map(|line| json!({ "level": line.level, "text": line.text }))
        .collect();
    Ok(json!({ "count": lines.len(), "messages": lines }).into())
}

/// What the page asked for over the network.
pub fn network_requests(ctx: &Ctx) -> Result<Out, String> {
    let matching = ctx.opt_str("url").unwrap_or("").to_lowercase();
    let only_bad = ctx
        .args
        .get("problems_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let requests: Vec<Value> = tab(ctx)?
        .events
        .requests()
        .iter()
        .filter(|request| request.url.to_lowercase().contains(&matching))
        .filter(|request| {
            !only_bad || request.failed.is_some() || request.status.is_some_and(|s| s >= 400)
        })
        .map(|request| {
            let mut out = json!({
                "method": request.method,
                "url": request.url,
                "kind": request.kind,
            });
            if let Some(status) = request.status {
                out["status"] = json!(status);
            }
            if let Some(why) = &request.failed {
                out["failed"] = json!(why);
            }
            out
        })
        .collect();
    Ok(json!({ "count": requests.len(), "requests": requests }).into())
}

/// Wait until the page says something, or stops saying it.
pub fn wait_for(ctx: &Ctx) -> Result<Out, String> {
    let appear = ctx.opt_str("text");
    let vanish = ctx.opt_str("text_gone");
    let seconds = ctx
        .args
        .get("seconds")
        .and_then(Value::as_f64)
        .unwrap_or(10.0)
        .clamp(0.0, 120.0);
    let tab = tab(ctx)?;
    if appear.is_none() && vanish.is_none() {
        // A bare sleep is a real answer to "the animation takes a moment", so it is allowed, but it
        // must be what the caller asked for rather than what they got by leaving an argument out.
        std::thread::sleep(Duration::from_secs_f64(seconds));
        return described(&tab, None, Some(format!("Waited {seconds} seconds.")));
    }

    let deadline = Instant::now() + Duration::from_secs_f64(seconds);
    loop {
        let text = page_text(&tab)?;
        let there = appear.is_none_or(|wanted| text.contains(wanted));
        let gone = vanish.is_none_or(|unwanted| !text.contains(unwanted));
        if there && gone {
            return described(&tab, None, Some("What you waited for happened.".to_owned()));
        }
        if Instant::now() >= deadline {
            let missing = match (appear, vanish) {
                (Some(wanted), _) if !text.contains(wanted) => {
                    format!("`{wanted}` never appeared")
                }
                (_, Some(unwanted)) => format!("`{unwanted}` is still on the page"),
                _ => "it never happened".to_owned(),
            };
            return Err(format!("after {seconds} seconds, {missing}"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ---- changing the page ----------------------------------------------------------------------------

/// Go to a page.
pub fn navigate(ctx: &Ctx) -> Result<Out, String> {
    let url = ctx.str("url")?.trim().to_owned();
    // A bare host is what a person types into the address bar, and refusing it would be pedantry.
    let url = if url.contains("://") || url.starts_with("data:") || url.starts_with("about:") {
        url
    } else {
        format!("https://{url}")
    };

    let tab = tab(ctx)?;
    let went = tab.page("Page.navigate", json!({ "url": url }))?;
    // Chrome answers with an error text rather than a failed command when the address itself is
    // the problem, so a caller told nothing would see an empty page and no reason for it.
    if let Some(why) = went.get("errorText").and_then(Value::as_str) {
        return Err(format!("cannot open {url}: {why}"));
    }
    described(&tab, None, Some(format!("Opened {url}.")))
}

/// Go back to the previous page.
pub fn navigate_back(ctx: &Ctx) -> Result<Out, String> {
    let tab = tab(ctx)?;
    let history = tab.page("Page.getNavigationHistory", json!({}))?;
    let at = history
        .get("currentIndex")
        .and_then(Value::as_i64)
        .ok_or("Chrome did not say where in the history this page is")?;
    if at == 0 {
        return Err("this tab has nowhere to go back to".to_owned());
    }
    let entry = history
        .get("entries")
        .and_then(Value::as_array)
        .and_then(|entries| entries.get((at - 1) as usize))
        .and_then(|entry| entry.get("id"))
        .and_then(Value::as_i64)
        .ok_or("the page before this one is not in the history any more")?;
    tab.page("Page.navigateToHistoryEntry", json!({ "entryId": entry }))?;
    described(&tab, None, Some("Went back.".to_owned()))
}

/// Click something.
pub fn click(ctx: &Ctx) -> Result<Out, String> {
    let handle = ctx.str("ref")?.to_owned();
    let button = ctx.opt_str("button").unwrap_or("left").to_owned();
    let times = if ctx.args.get("double").and_then(Value::as_bool) == Some(true) {
        2
    } else {
        1
    };
    if !["left", "right", "middle"].contains(&button.as_str()) {
        return Err(format!(
            "`{button}` is not a mouse button: left, right, or middle"
        ));
    }

    let tab = tab(ctx)?;
    let target = act::resolve(&tab.refs(), &handle)?;
    act::click(&tab, &target, &button, times)?;
    let what = format!("Clicked {} \"{}\".", target.role, target.name);
    described(&tab, None, Some(what))
}

/// Move the pointer over something, without clicking.
pub fn hover(ctx: &Ctx) -> Result<Out, String> {
    let handle = ctx.str("ref")?.to_owned();
    let tab = tab(ctx)?;
    let target = act::resolve(&tab.refs(), &handle)?;
    act::hover(&tab, &target)?;
    let what = format!("Hovered over {} \"{}\".", target.role, target.name);
    described(&tab, None, Some(what))
}

/// Put text into a field.
pub fn type_text(ctx: &Ctx) -> Result<Out, String> {
    let handle = ctx.str("ref")?.to_owned();
    let text = ctx.str("text")?.to_owned();
    let keep = ctx.args.get("append").and_then(Value::as_bool) == Some(true);
    let submit = ctx.args.get("submit").and_then(Value::as_bool) == Some(true);

    let tab = tab(ctx)?;
    let target = act::resolve(&tab.refs(), &handle)?;
    act::fill(&tab, &target, &text, keep)?;
    if submit {
        act::press(&tab, "Enter", 0)?;
    }
    let what = format!(
        "Typed into {} \"{}\"{}.",
        target.role,
        target.name,
        if submit { " and pressed Enter" } else { "" }
    );
    described(&tab, None, Some(what))
}

/// Fill several fields in one go.
pub fn fill_form(ctx: &Ctx) -> Result<Out, String> {
    let fields = ctx
        .args
        .get("fields")
        .and_then(Value::as_array)
        .ok_or("`fields` is required and must be a list of { ref, value }")?
        .clone();

    let tab = tab(ctx)?;
    let mut filled = 0;
    for field in &fields {
        let handle = field
            .get("ref")
            .and_then(Value::as_str)
            .ok_or("every field needs a `ref`")?;
        let value = field
            .get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("the field {handle} needs a `value`"))?;
        let target = act::resolve(&tab.refs(), handle)?;
        // A form is filled one field at a time and stops at the first that will not take a
        // value. Going on would leave a form half filled with no way to tell which half.
        act::fill(&tab, &target, value, false)
            .map_err(|e| format!("filled {filled} of {} fields, then {e}", fields.len()))?;
        filled += 1;
    }
    described(&tab, None, Some(format!("Filled {filled} fields.")))
}

/// Give files to the chooser that a click opens.
pub fn upload(ctx: &Ctx) -> Result<Out, String> {
    let handle = ctx.str("ref")?.to_owned();
    let named: Vec<String> = ctx
        .args
        .get("paths")
        .and_then(Value::as_array)
        .map(|paths| {
            paths
                .iter()
                .filter_map(|path| path.as_str().map(str::to_owned))
                .collect()
        })
        .filter(|paths: &Vec<String>| !paths.is_empty())
        .ok_or("`paths` is required and must be a list of files on this machine")?;
    // Chrome takes any string and says nothing about a file that is not there, so the page would get
    // an empty file with a name. Checked here, where a missing file can be named.
    let mut paths = Vec::new();
    for name in &named {
        let path = std::fs::canonicalize(name).map_err(|e| format!("{name}: {e}"))?;
        if !path.is_file() {
            return Err(format!("{name} is not a file"));
        }
        paths.push(path.display().to_string());
    }

    let tab = tab(ctx)?;
    let target = act::resolve(&tab.refs(), &handle)?;
    act::upload(&tab, &target, &paths)?;
    let names: Vec<&str> = named
        .iter()
        .map(|name| name.rsplit('/').next().unwrap_or(name))
        .collect();
    let what = format!(
        "Gave {} to the file chooser that {} \"{}\" opened.",
        names.join(", "),
        target.role,
        target.name
    );
    described(&tab, None, Some(what))
}

/// Choose from a dropdown.
pub fn select_option(ctx: &Ctx) -> Result<Out, String> {
    let handle = ctx.str("ref")?.to_owned();
    let wanted: Vec<String> = ctx
        .args
        .get("values")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect()
        })
        .ok_or("`values` is required and must be a list of strings")?;

    let tab = tab(ctx)?;
    let target = act::resolve(&tab.refs(), &handle)?;
    let chosen = act::choose(&tab, &target, &wanted)?;
    described(&tab, None, Some(format!("Chose {}.", chosen.join(", "))))
}

/// Press a key.
pub fn press_key(ctx: &Ctx) -> Result<Out, String> {
    let key = ctx.str("key")?.to_owned();
    // Chrome takes the modifiers as one number, which nobody should have to know.
    let held = ctx
        .args
        .get("hold")
        .and_then(Value::as_array)
        .map(|held| {
            held.iter()
                .filter_map(Value::as_str)
                .map(|name| match name.to_lowercase().as_str() {
                    "alt" => 1,
                    "control" | "ctrl" => 2,
                    "meta" | "command" | "super" => 4,
                    "shift" => 8,
                    _ => 0,
                })
                .sum()
        })
        .unwrap_or(0);

    let tab = tab(ctx)?;
    act::press(&tab, &key, held)?;
    described(&tab, None, Some(format!("Pressed {key}.")))
}

/// Run JavaScript in the page.
pub fn evaluate(ctx: &Ctx) -> Result<Out, String> {
    let script = ctx.str("script")?.to_owned();
    let handle = ctx.opt_str("ref").map(str::to_owned);

    let tab = tab(ctx)?;
    let said = match &handle {
        Some(handle) => {
            let target = act::resolve(&tab.refs(), handle)?;
            let resolved = tab.inside(
                target.frame.as_deref(),
                "DOM.resolveNode",
                json!({ "backendNodeId": target.backend_id }),
            )?;
            let object_id = resolved
                .pointer("/object/objectId")
                .and_then(Value::as_str)
                .ok_or("that element is not on the page any more")?;
            tab.inside(
                target.frame.as_deref(),
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": script,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )?
        }
        None => tab.page(
            "Runtime.evaluate",
            json!({ "expression": script, "returnByValue": true, "awaitPromise": true }),
        )?,
    };

    // A script that throws is the caller's answer, not a transport failure: they wrote it and
    // they are the one who can fix it.
    if let Some(thrown) = said.pointer("/exceptionDetails") {
        let described = thrown
            .pointer("/exception/description")
            .or_else(|| thrown.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("the script threw");
        return Err(described.to_owned());
    }
    Ok(json!({ "result": said.pointer("/result/value").cloned().unwrap_or(Value::Null) }).into())
}

/// Change the size of the page.
pub fn resize(ctx: &Ctx) -> Result<Out, String> {
    let width = ctx.i64("width")?.clamp(200, 10000) as u32;
    let height = ctx.i64("height")?.clamp(200, 10000) as u32;
    let tab = tab(ctx)?;
    config::save(|settings| {
        settings.width = width;
        settings.height = height;
    })?;
    described(
        &tab,
        None,
        Some(format!("The page is now {width} by {height}.")),
    )
}

/// List the tabs, or open or close one.
pub fn tabs(ctx: &Ctx) -> Result<Out, String> {
    let doing = ctx.opt_str("action").unwrap_or("list");
    let mut out = json!({});
    match doing {
        "list" => {}
        "open" => {
            let url = ctx.opt_str("url").unwrap_or("about:blank");
            let tab = config::open_tab(url, ctx.opt_str("name"))?;
            out["opened"] = json!(tab.target);
        }
        "close" => {
            let wanted = ctx
                .str("tab")
                .map_err(|_| "`close` needs a `tab`: its name, or the id this tool listed")?;
            out["closed"] = json!(config::close_tab(wanted)?);
        }
        other => {
            return Err(format!(
                "`{other}` is not something to do with a tab: list, open, or close"
            ));
        }
    }
    // Each tab is named by its own id rather than by where it sits in this list. Chrome does not
    // return them in the order they appear along the top, and the order it does return them in
    // changes when a tab is opened, so a number read from one listing can name a different tab by
    // the next call. Closing the wrong tab loses whatever was typed into it.
    let listed: Vec<Value> = config::tabs()?
        .into_iter()
        // Chrome answers `closeTarget` before the tab is out of its list, so the one just closed
        // can still be in it.
        .filter(|tab| tab["tab"] != out["closed"])
        .collect();
    out["tabs"] = json!(listed);
    Ok(out.into())
}

/// List the apps, or start or stop one.
pub fn apps(ctx: &Ctx) -> Result<Out, String> {
    let doing = ctx.opt_str("action").unwrap_or("list");
    let mut out = json!({});
    if doing != "list" {
        let name = ctx
            .str("app")
            .map_err(|_| format!("`{doing}` needs an `app`, by the name this tool lists"))?;
        match doing {
            "launch" => {
                let binary = config::settings()?.app(name)?.binary.clone();
                if !binary.exists() {
                    return Err(format!(
                        "{name} is set up to run {}, and that is no longer on this machine. Ask the \
                         person whether to remove it with `remove_app`, or to point it at the \
                         program's new place with `set_app`.",
                        binary.display()
                    ));
                }
                let started = config::launch(name)?;
                out["did"] = json!(if started {
                    format!("Started {name}. Its windows are in `tabs` now, under `app`: {name}.")
                } else {
                    format!("{name} was already running.")
                });
            }
            "quit" => {
                config::settings()?.app(name)?;
                config::quit(name);
                out["did"] = json!(format!("Stopped {name}."));
            }
            other => {
                return Err(format!(
                    "`{other}` is not something to do with an app: list, launch, or quit"
                ));
            }
        }
    }
    let up = config::running();
    // Checked on every call, so a program that was uninstalled or moved shows up the next time
    // anybody looks, and not only when somebody tries to start it.
    let listed: Vec<Value> = config::settings()?
        .apps
        .iter()
        .map(|(name, app)| {
            let mut listed = json!({
                "app": name,
                "binary": app.binary.display().to_string(),
                "running": up.contains(name),
            });
            if !app.binary.exists() {
                listed["missing"] = json!(true);
            }
            listed
        })
        .collect();
    out["apps"] = json!(listed);
    out["browser_running"] = json!(up.iter().any(|name| name == config::BROWSER));
    Ok(out.into())
}

/// Answer a dialog the page has opened.
pub fn handle_dialog(ctx: &Ctx) -> Result<Out, String> {
    let accept = ctx
        .args
        .get("accept")
        .and_then(Value::as_bool)
        .ok_or("`accept` is required: true presses OK, false presses Cancel")?;
    let typed = ctx.opt_str("text").unwrap_or("").to_owned();

    let tab = tab(ctx)?;
    let waiting = tab
        .events
        .dialog()
        .ok_or("no dialog is open. A page opens one with alert, confirm, or prompt.")?;
    tab.page(
        "Page.handleJavaScriptDialog",
        json!({ "accept": accept, "promptText": typed }),
    )?;
    tab.events.dialog_closed();
    let what = format!(
        "{} the {} that said \"{}\".",
        if accept { "Accepted" } else { "Dismissed" },
        waiting.kind,
        waiting.message
    );
    described(&tab, None, Some(what))
}

// ---- the admin door -------------------------------------------------------------------------------

/// Change which browser is run and how.
pub fn set_browser(ctx: &Ctx) -> Result<Out, String> {
    let binary = ctx.opt_str("binary").map(PathBuf::from);
    let profile = ctx.opt_str("profile").map(PathBuf::from);
    let headless = ctx.args.get("headless").and_then(Value::as_bool);

    if let Some(binary) = &binary
        && !binary.exists()
    {
        return Err(format!("there is no {} on this machine", binary.display()));
    }

    let settings = config::save(|settings| {
        if let Some(binary) = binary {
            settings.binary = binary;
        }
        if let Some(profile) = profile {
            settings.profile = profile;
        }
        if let Some(headless) = headless {
            settings.headless = headless;
        }
    })?;
    mcp::changed(mcp::STATUS);
    mcp::relist();
    Ok(json!({
        "browser": settings.binary.display().to_string(),
        "profile": settings.profile.display().to_string(),
        "headless": settings.headless,
        "note": "The running browser was closed if any of this changed it. The next tool call starts one.",
    })
    .into())
}

/// Name an app, or change how it starts. An app whose settings changed is stopped, so the next
/// start uses them.
pub fn set_app(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("name")?.trim().to_owned();
    // The name becomes a directory when no profile is given, so it must not be able to climb out.
    let word = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if name.is_empty() || !word || name == config::BROWSER {
        return Err(format!(
            "`name` must be one word of letters, digits, `-` or `_`, and not `{}`, which is the \
             browser",
            config::BROWSER
        ));
    }
    // A directory of its own, so the app starts beside a copy the person has open rather than
    // handing over to it. It is under data, because the sign-in in it exists nowhere else.
    let own = mcp::xdg::data("browser")?.join("apps").join(&name);
    let binary = ctx.opt_str("binary").map(PathBuf::from);
    let profile = ctx.opt_str("profile").map(PathBuf::from);
    let headless = ctx.args.get("headless").and_then(Value::as_bool);
    if let Some(binary) = &binary
        && !binary.exists()
    {
        return Err(format!("there is no {} on this machine", binary.display()));
    }
    // Checked before anything is saved, so a failed call leaves no app behind that cannot start.
    if binary.is_none() && config::settings()?.app(&name).is_err() {
        return Err(format!(
            "`{name}` is a new app, so it needs a `binary`: the program to run, such as \
             /home/me/.local/opt/jlcone/jlcone."
        ));
    }

    let settings = config::save(|settings| {
        let app = settings
            .apps
            .entry(name.clone())
            .or_insert_with(|| config::App {
                binary: PathBuf::new(),
                profile: PathBuf::new(),
                headless: false,
            });
        if let Some(binary) = binary {
            app.binary = binary;
        }
        if let Some(profile) = profile {
            app.profile = profile;
        }
        if app.profile.as_os_str().is_empty() {
            app.profile = own;
        }
        if let Some(headless) = headless {
            app.headless = headless;
        }
    })?;
    let app = settings.app(&name)?;
    mcp::changed(mcp::STATUS);
    Ok(json!({
        "app": name,
        "binary": app.binary.display().to_string(),
        "profile": app.profile.display().to_string(),
        "headless": app.headless,
        "note": "An agent starts it with `apps` on the page door. If it was running, it was stopped.",
    })
    .into())
}

/// Forget an app, stopping it if it is running.
pub fn remove_app(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("name")?.to_owned();
    config::settings()?.app(&name)?;
    config::save(|settings| {
        settings.apps.remove(&name);
    })?;
    config::quit(&name);
    mcp::changed(mcp::STATUS);
    Ok(format!("`{name}` is forgotten, and stopped if it was running.").into())
}

/// Change the switches for the tools that act on a page. The lib announces the changed tool list to
/// the page door's connections on its own.
pub fn offer_tools(ctx: &Ctx) -> Result<Out, String> {
    let now = crate::offered::set(ctx.args)?;
    mcp::changed(mcp::STATUS);
    Ok(crate::offered::describe(now).into())
}

/// Open a plain browser so a person can sign in by hand.
pub fn sign_in(ctx: &Ctx) -> Result<Out, String> {
    let open = ctx.opt_str("url").unwrap_or("about:blank");
    let settings = config::sign_in(open)?;
    mcp::changed(mcp::STATUS);
    Ok(json!({
        "opened": open,
        "profile": settings.profile.display().to_string(),
        "note": "A window is open on this machine with nothing attached to it. Tell the person to \
                 sign in there and close it. Until they do, a tool that needs the browser answers \
                 that the profile is busy, because Chrome allows one process per profile. Tabs in \
                 the apps still work. What they sign into stays in the profile, so the next page \
                 tool starts already signed in.",
    })
    .into())
}

/// Close the browser and every app. The next page tool starts a new browser.
pub fn stop(_: &Ctx) -> Result<Out, String> {
    config::stop();
    mcp::changed(mcp::STATUS);
    Ok(
        "The browser and every app are closed. The next tool call on the page door starts a new \
        browser."
            .into(),
    )
}

// ---- shared ---------------------------------------------------------------------------------------

/// Wait for the page to settle, snapshot it, and answer with both.
///
/// This is the answer to every tool that changes something. The snapshot it returns is the one whose
/// handles the next call uses, which is why it is stored here rather than by each caller.
fn described(tab: &Tab, depth: Option<usize>, did: Option<String>) -> Result<Out, String> {
    let now = Stamp::now();
    // A page showing a dialog has its renderer stopped, so it can neither finish loading nor describe
    // itself. Asking anyway would fail, and the failure would hide what actually happened, which is
    // that the page is waiting for somebody to press a button.
    if let Some(dialog) = tab.events.dialog() {
        tab.refs().clear();
        return Ok(json!({
            "did": did.unwrap_or_else(|| "The page opened a dialog.".to_owned()),
            "dialog": {
                "kind": dialog.kind,
                "message": dialog.message,
                "note": "The page is waiting and can do nothing else. Call `handle_dialog` to answer \
                         it, then look at the page again.",
            },
            "now": tz::format(now),
            "timezone": tz::here(now).0,
        })
        .into());
    }

    settle(tab);
    let mut shot = snapshot::take(tab, depth)?;
    *tab.refs() = shot.refs;
    let dropped = snapshot::shorten(&mut shot.text, PAGE_LIMIT);

    let mut out = json!({
        "tab": tab.target,
        "url": shot.url,
        "title": shot.title,
        "page": shot.text,
        // The clock, so a caller reading a date off the page knows what "today" is here.
        "now": tz::format(now),
        "timezone": tz::here(now).0,
    });
    if let Some(did) = did {
        out["did"] = json!(did);
    }
    if dropped > 0 {
        out["cut"] = json!(format!(
            "The page goes on for {dropped} more lines. Their handles work. `find` searches the \
             whole page, and `depth` gives a shorter outline."
        ));
    }
    Ok(out.into())
}

/// Wait until the page has finished loading, or until [`SETTLE`] runs out.
fn settle(tab: &Tab) {
    let deadline = Instant::now() + SETTLE;
    while Instant::now() < deadline {
        let ready = tab.page(
            "Runtime.evaluate",
            json!({ "expression": "document.readyState", "returnByValue": true }),
        );
        match ready.as_ref().map(|said| said.pointer("/result/value")) {
            Ok(Some(Value::String(state))) if state == "complete" => return,
            // A page that cannot be asked is a page mid-navigation. Asking again is the whole plan.
            Err(_) => {}
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The text a person would see on the page, for `wait_for`.
fn page_text(tab: &Tab) -> Result<String, String> {
    let said = tab.page(
        "Runtime.evaluate",
        json!({ "expression": "document.body ? document.body.innerText : ''", "returnByValue": true }),
    )?;
    Ok(said
        .pointer("/result/value")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned())
}
