//! The browser this daemon runs, and the settings that decide how.
//!
//! One browser, started on the first tool call and kept for the life of the daemon. A tool asks for
//! one tab of it by name or by Chrome's id, gets a shared handle, and the lock on the session is let go
//! before the tool does its work. So two agents in two tabs run at the same time, and a `wait_for` in
//! one never holds up a click in the other.
//!
//! Whether the window is visible is worked out rather than assumed. A daemon started from a graphical
//! session should show its window, because that is how a person logs into a site by hand and how they
//! see what an agent is doing. A daemon on a machine with no display has no such choice, and starting
//! a visible Chrome there fails with a message about X. So the default follows the environment, and a
//! person who wants the other one says so on the admin door.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mcp::{Value, json, store, xdg};

use crate::cdp::{Cdp, Tab};
use crate::chrome::{self, Chrome};

/// The settings file, under `$XDG_CONFIG_HOME/mcp-browser/`.
const FILE: &str = "browser.json";

/// How long to wait for a started browser to open its first window.
const FIRST_WINDOW: Duration = Duration::from_secs(15);

/// How the browser is started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub binary: PathBuf,
    /// The profile directory: cookies, logins, extensions. It is the only copy of what a person has
    /// signed into here, so it is data, not cache.
    pub profile: PathBuf,
    pub headless: bool,
    pub width: u32,
    pub height: u32,
}

impl Settings {
    /// What to use when nothing has been set.
    fn fresh() -> Result<Settings, String> {
        Ok(Settings {
            binary: chrome::found().ok_or(
                "no Chrome on this machine. Install google-chrome or chromium, or name another \
                 build with `set_browser` on the admin door.",
            )?,
            profile: xdg::data("browser")?.join("profile"),
            // No display means no visible window is possible, so the choice is made for us.
            headless: std::env::var_os("WAYLAND_DISPLAY").is_none()
                && std::env::var_os("DISPLAY").is_none(),
            width: 1280,
            height: 800,
        })
    }
}

/// The settings, once read.
static SETTINGS: Mutex<Option<Settings>> = Mutex::new(None);
/// The running browser, and what the last snapshot named.
static SESSION: Mutex<Option<Session>> = Mutex::new(None);
/// A plain browser a person is signing in with, while one is open.
///
/// It and [`SESSION`] are never both filled: Chrome allows one process per profile, so opening one
/// closes the other. Which of the two is open decides what the page door can do.
static SIGNING_IN: Mutex<Option<Child>> = Mutex::new(None);

/// A browser that is running, the connection to it, and the tabs this daemon is attached to.
struct Session {
    /// Killed when this is dropped, which is what stops a window outliving the daemon.
    _chrome: Chrome,
    cdp: Arc<Cdp>,
    /// By Chrome's id. A tab the person opened by hand is not here until a tool names it.
    tabs: HashMap<String, Arc<Tab>>,
}

impl Session {
    /// The tab called `wanted`, by the name its opener gave it or by Chrome's id, attaching to it if
    /// this is the first time a tool names it.
    fn tab(&mut self, wanted: &str) -> Result<Arc<Tab>, String> {
        // A tab the person closed is still here until something asks for it.
        self.tabs.retain(|_, tab| !tab.gone());
        if let Some(tab) = self
            .tabs
            .values()
            .find(|tab| tab.target == wanted || tab.name.as_deref() == Some(wanted))
        {
            return Ok(tab.clone());
        }
        let tab = self.cdp.attach(wanted).map_err(|e| {
            if e.contains("No target with given id") {
                format!(
                    "there is no tab `{wanted}`. Call `tabs` for the ones that are open; one that \
                     was open may have been closed since, and a name belongs to the tab that \
                     `tabs` opened with it."
                )
            } else {
                e
            }
        })?;
        Ok(self.keep(tab))
    }

    fn keep(&mut self, tab: Tab) -> Arc<Tab> {
        let tab = Arc::new(tab);
        self.tabs.insert(tab.target.clone(), tab.clone());
        tab
    }
}

/// How the browser is started right now.
pub fn settings() -> Result<Settings, String> {
    let mut cached = mcp::lock(&SETTINGS, "the browser settings");
    if let Some(known) = cached.as_ref() {
        return Ok(known.clone());
    }

    let mut settings = Settings::fresh()?;
    if let Some(saved) = store::load(&xdg::config("browser")?, FILE)? {
        let text = |key: &str| saved.get(key).and_then(Value::as_str).map(PathBuf::from);
        let flag = |key: &str| saved.get(key).and_then(Value::as_bool);
        let size = |key: &str| saved.get(key).and_then(Value::as_u64).map(|n| n as u32);
        if let Some(binary) = text("binary") {
            settings.binary = binary;
        }
        if let Some(profile) = text("profile") {
            settings.profile = profile;
        }
        if let Some(headless) = flag("headless") {
            settings.headless = headless;
        }
        if let Some(width) = size("width") {
            settings.width = width;
        }
        if let Some(height) = size("height") {
            settings.height = height;
        }
    }
    *cached = Some(settings.clone());
    Ok(settings)
}

/// Change the settings, and stop the browser so the next call starts one that matches.
pub fn save(changed: impl FnOnce(&mut Settings)) -> Result<Settings, String> {
    let mut settings = settings()?;
    let before = settings.clone();
    changed(&mut settings);
    store::save(
        &xdg::config("browser")?,
        FILE,
        &json!({
            "binary": settings.binary.display().to_string(),
            "profile": settings.profile.display().to_string(),
            "headless": settings.headless,
            "width": settings.width,
            "height": settings.height,
        }),
    )?;
    *mcp::lock(&SETTINGS, "the browser settings") = Some(settings.clone());

    // Only a change the running browser cannot follow costs it its life.
    let same_browser = (&before.binary, &before.profile, before.headless)
        == (&settings.binary, &settings.profile, settings.headless);
    if !same_browser {
        stop();
    } else if (before.width, before.height) != (settings.width, settings.height) {
        // One window holds every tab, so any tab will do to size it by.
        let _ = any_tab().and_then(|tab| resize(&tab, settings.width, settings.height));
    }
    Ok(settings)
}

/// Close whichever browser is open. The next page tool starts a new automated one.
pub fn stop() {
    *mcp::lock(&SESSION, "the browser session") = None;
    if let Some(mut window) = mcp::lock(&SIGNING_IN, "the sign-in window").take() {
        chrome::stop_group(window.id());
        let _ = window.kill();
        let _ = window.wait();
    }
}

/// Whether a sign-in window is still open, forgetting it once the person has closed it.
///
/// Asked before anything touches the automated browser, because both want the same profile and
/// Chrome gives it to one of them.
pub fn signing_in() -> bool {
    let mut slot = mcp::lock(&SIGNING_IN, "the sign-in window");
    let Some(window) = slot.as_mut() else {
        return false;
    };
    match window.try_wait() {
        // Closed by the person, which is how this ends. The profile is free again.
        Ok(Some(_)) => {
            *slot = None;
            false
        }
        Ok(None) => true,
        // We cannot tell, so say it is still open: refusing a tool is recoverable, and starting a
        // second Chrome on one profile is the failure this is here to prevent.
        Err(_) => true,
    }
}

/// Open a plain browser on this profile so a person can sign in by hand.
pub fn sign_in(open: &str) -> Result<Settings, String> {
    if signing_in() {
        return Err(
            "a sign-in window is already open on this profile. Finish there and close it."
                .to_owned(),
        );
    }
    let settings = settings()?;
    // A window nobody can see is no use for signing in, and starting one would look like it had
    // worked. Refusing here says which setting is in the way.
    if settings.headless {
        return Err(
            "this browser is set to run without a window, so there would be nothing to sign in \
             with. Turn that off with `set_browser` on the admin door first."
                .to_owned(),
        );
    }
    // The automated browser has to let the profile go first; Chrome allows one process per profile.
    stop();
    let window = chrome::plain(&settings, open)?;
    *mcp::lock(&SIGNING_IN, "the sign-in window") = Some(window);
    Ok(settings)
}

/// The running browser, starting one if none is running.
///
/// A browser that has died since the last call is replaced rather than reported: Chrome closed by the
/// person, or gone with a crash, is a normal thing to find, and a tool that answered "the browser is
/// gone" would leave the caller with nothing to do but ask again.
fn session() -> Result<std::sync::MutexGuard<'static, Option<Session>>, String> {
    // A sign-in window holds the profile, so the automated browser cannot start while one is open.
    // Saying so beats letting Chrome refuse, which reads as a fault in this daemon.
    if signing_in() {
        return Err(
            "a sign-in window is open on this profile right now, and Chrome allows one process per \
             profile. Finish signing in and close that window, then try again."
                .to_owned(),
        );
    }
    let mut slot = mcp::lock(&SESSION, "the browser session");
    // Liveness is the protocol, not the process: `alive` is false because the reader thread saw the
    // connection end, which is the browser itself saying so.
    if slot.as_ref().is_some_and(|session| !session.cdp.alive()) {
        *slot = None;
    }
    if slot.is_none() {
        *slot = Some(start()?);
    }
    Ok(slot)
}

/// Any open tab, for a command that is about the window rather than a page.
fn any_tab() -> Result<Arc<Tab>, String> {
    let mut slot = session()?;
    let session = slot.as_mut().ok_or("the browser did not start")?;
    let first = pages(&session.cdp)?
        .first()
        .and_then(|page| page["targetId"].as_str())
        .ok_or("the browser has no tab")?
        .to_owned();
    session.tab(&first)
}

/// The tab a tool was asked to work in.
///
/// Named, it is that tab, by the name its opener gave it or by Chrome's id. Unnamed, it is the one tab
/// the browser has, and with several open the answer is a refusal that lists them: guessing would put
/// one agent's click into another agent's page.
pub fn tab(wanted: Option<&str>) -> Result<Arc<Tab>, String> {
    let mut slot = session()?;
    let session = slot.as_mut().ok_or("the browser did not start")?;
    if let Some(wanted) = wanted {
        return session.tab(wanted);
    }
    let open = pages(&session.cdp)?;
    match open.as_slice() {
        [] => Err("the browser has no tab. Open one with `tabs`.".to_owned()),
        [only] => session.tab(only["targetId"].as_str().unwrap_or_default()),
        several => {
            let listed: Vec<String> = several
                .iter()
                .map(|page| {
                    let id = page["targetId"].as_str().unwrap_or_default();
                    match session.tabs.get(id).and_then(|tab| tab.name.as_deref()) {
                        Some(name) => format!("`{name}` ({id})"),
                        None => format!("`{id}`"),
                    }
                })
                .collect();
            Err(format!(
                "several tabs are open, so say which with `tab`: {}. Open one of your own with \
                 `tabs` and give it a name.",
                listed.join(", ")
            ))
        }
    }
}

/// Open a tab, and attach to it under `name`.
pub fn open_tab(url: &str, name: Option<&str>) -> Result<Arc<Tab>, String> {
    let mut slot = session()?;
    let session = slot.as_mut().ok_or("the browser did not start")?;
    session.tabs.retain(|_, tab| !tab.gone());
    if let Some(name) = name
        && let Some(taken) = session
            .tabs
            .values()
            .find(|tab| tab.name.as_deref() == Some(name))
    {
        return Err(format!(
            "a tab called `{name}` is already open, at {}. Work in that one, or pick another name.",
            taken.target
        ));
    }
    let made = session
        .cdp
        .browser("Target.createTarget", json!({ "url": url }))?;
    let target = made
        .get("targetId")
        .and_then(Value::as_str)
        .ok_or("Chrome opened a tab without saying which")?;
    let mut tab = session.cdp.attach(target)?;
    tab.name = name.map(str::to_owned);
    Ok(session.keep(tab))
}

/// Close a tab, by name or by Chrome's id.
pub fn close_tab(wanted: &str) -> Result<String, String> {
    let mut slot = session()?;
    let session = slot.as_mut().ok_or("the browser did not start")?;
    let tab = session.tab(wanted)?;
    session
        .cdp
        .browser("Target.closeTarget", json!({ "targetId": tab.target }))?;
    session.tabs.remove(&tab.target);
    Ok(tab.target.clone())
}

/// The tabs that hold a page, in the order Chrome lists them, each with the name a tool gave it.
pub fn tabs() -> Result<Vec<Value>, String> {
    let mut slot = session()?;
    let session = slot.as_mut().ok_or("the browser did not start")?;
    session.tabs.retain(|_, tab| !tab.gone());
    Ok(pages(&session.cdp)?
        .iter()
        .map(|page| {
            let id = page["targetId"].as_str().unwrap_or_default();
            let mut listed = json!({
                "tab": id,
                "title": page["title"].as_str().unwrap_or_default(),
                "url": page["url"].as_str().unwrap_or_default(),
            });
            if let Some(name) = session.tabs.get(id).and_then(|tab| tab.name.as_deref()) {
                listed["name"] = json!(name);
            }
            listed
        })
        .collect())
}

/// The tabs that hold a page, as Chrome describes them.
fn pages(cdp: &Cdp) -> Result<Vec<Value>, String> {
    let targets = cdp.browser("Target.getTargets", json!({}))?;
    Ok(targets
        .get("targetInfos")
        .and_then(Value::as_array)
        .map(|targets| {
            targets
                .iter()
                .filter(|target| target["type"] == "page")
                .cloned()
                .collect()
        })
        .unwrap_or_default())
}

/// Start Chrome, connect to it, and attach to its first tab.
fn start() -> Result<Session, String> {
    let settings = settings()?;
    let chrome = Chrome::launch(&settings)?;
    let cdp = Arc::new(Cdp::connect("127.0.0.1", chrome.port, &chrome.path)?);

    // Chrome has its first tab up by the time it writes the port file. An Electron app writes the
    // file first and opens its window a moment later, so the first tab is waited for rather than
    // demanded.
    let deadline = std::time::Instant::now() + FIRST_WINDOW;
    let first = loop {
        if let Some(id) = pages(&cdp)?
            .first()
            .and_then(|page| page["targetId"].as_str())
        {
            break id.to_owned();
        }
        if std::time::Instant::now() >= deadline {
            return Err("the browser started with no tab in it".to_owned());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut session = Session {
        _chrome: chrome,
        cdp: cdp.clone(),
        tabs: HashMap::new(),
    };
    let tab = session.keep(cdp.attach(&first)?);
    // An Electron app keeps the window size it chose; only a browser takes the one in the settings.
    if sizable(&tab)? {
        resize(&tab, settings.width, settings.height)?;
    }
    Ok(session)
}

/// Whether the running program lets its window be sized over the protocol.
///
/// Chrome does. An Electron app has no `Browser.getWindowForTarget` at all, and JLCONE is the one
/// that showed it: asking for the window is the one command that a start on it cannot survive.
fn sizable(tab: &Tab) -> Result<bool, String> {
    match tab.browser(
        "Browser.getWindowForTarget",
        json!({ "targetId": tab.target }),
    ) {
        Ok(_) => Ok(true),
        Err(e) if e.contains("wasn't found") => Ok(false),
        Err(e) => Err(e),
    }
}

/// Size the window so that the page inside it measures `width` by `height`.
///
/// Chrome's `--window-size` sizes the window with its frame on; a page that lays out at 1280 wants
/// 1280 of page. The frame's share is not known in advance, so the window is set once, the page is
/// asked what it got, and the difference is added. Two commands instead of one, and the person's
/// window stays a real window: no device emulation, so a window they drag or maximize afterwards is
/// laid out at the size they gave it, in every tab.
pub fn resize(tab: &Tab, width: u32, height: u32) -> Result<(), String> {
    let window = tab.browser(
        "Browser.getWindowForTarget",
        json!({ "targetId": tab.target }),
    )?;
    let id = window["windowId"]
        .as_u64()
        .ok_or("Chrome named no window for the tab")?;
    let bounds = |w: u32, h: u32| {
        tab.browser(
            "Browser.setWindowBounds",
            json!({ "windowId": id, "bounds": { "width": w, "height": h, "windowState": "normal" } }),
        )
    };
    bounds(width, height)?;
    let measured = tab.page(
        "Runtime.evaluate",
        json!({ "expression": "[innerWidth, innerHeight]", "returnByValue": true }),
    )?;
    let got = |i: usize| {
        measured
            .pointer(&format!("/result/value/{i}"))
            .and_then(Value::as_u64)
            .map(|n| n as u32)
    };
    if let (Some(w), Some(h)) = (got(0), got(1))
        && (w, h) != (width, height)
    {
        bounds(
            width + width.saturating_sub(w),
            height + height.saturating_sub(h),
        )?;
    }
    Ok(())
}

/// What the status card shows. Settings only, and never a command to Chrome: a page reads this on
/// every load and subscribes to it, so a browser that was slow to answer would make the page hang.
pub fn status() -> Value {
    match settings() {
        Ok(settings) => json!({
            "browser": settings.binary.display().to_string(),
            "profile": settings.profile.display().to_string(),
            "headless": settings.headless,
            "width": settings.width,
            "height": settings.height,
            // Whether a window is up right now. This is the only field that is about the moment
            // rather than the settings, and it is read from the slot without touching Chrome.
            "running": mcp::lock(&SESSION, "the browser session")
                .as_ref()
                .is_some_and(|session| session.cdp.alive()),
            // A person signing in by hand right now. The page door answers nothing until they are
            // done, so the card says which of the two browsers has the profile.
            "signing_in": signing_in(),
        }),
        Err(e) => json!({ "problem": e }),
    }
}
