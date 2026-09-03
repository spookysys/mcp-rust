//! The browser this daemon runs, and the settings that decide how.
//!
//! One browser, started on the first tool call and kept for the life of the daemon. A tool takes the
//! session out of the slot, releases the lock, does its work, and puts it back, so the lock is never
//! held across a round trip to Chrome and the admin tools never wait behind a slow page.
//!
//! Whether the window is visible is worked out rather than assumed. A daemon started from a graphical
//! session should show its window, because that is how a person logs into a site by hand and how they
//! see what an agent is doing. A daemon on a machine with no display has no such choice, and starting
//! a visible Chrome there fails with a message about X. So the default follows the environment, and a
//! person who wants the other one says so on the admin door.

use std::path::PathBuf;
use std::process::Child;
use std::sync::Mutex;

use mcp::{Value, json, store, xdg};

use crate::cdp::Cdp;
use crate::chrome::{self, Chrome};
use crate::snapshot::Refs;

/// The settings file, under `$XDG_CONFIG_HOME/mcp-browser/`.
const FILE: &str = "browser.json";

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

/// A browser that is running, and the connection driving it.
pub struct Session {
    /// Killed when this is dropped, which is what stops a window outliving the daemon.
    _chrome: Chrome,
    pub cdp: Cdp,
    /// The handles the last snapshot handed out. Cleared whenever the page changes under them.
    pub refs: Refs,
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
        let _ = with_browser(|session| resize(&session.cdp, settings.width, settings.height));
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

/// Run `work` against the browser, starting one if none is running.
///
/// A browser that has died since the last call is replaced rather than reported: Chrome closed by the
/// person, or gone with a crash, is a normal thing to find, and a tool that answered "the browser is
/// gone" would leave the caller with nothing to do but ask again.
pub fn with_browser<T>(work: impl FnOnce(&mut Session) -> Result<T, String>) -> Result<T, String> {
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
    let session = slot.as_mut().ok_or("the browser did not start")?;
    work(session)
}

/// Start Chrome, connect to it, and attach to its first tab.
fn start() -> Result<Session, String> {
    let settings = settings()?;
    let chrome = Chrome::launch(&settings)?;
    let cdp = Cdp::connect("127.0.0.1", chrome.port, &chrome.path)?;

    let targets = cdp.browser("Target.getTargets", json!({}))?;
    let page = targets
        .get("targetInfos")
        .and_then(Value::as_array)
        .and_then(|targets| targets.iter().find(|target| target["type"] == "page"))
        .and_then(|target| target["targetId"].as_str())
        .ok_or("the browser started with no tab in it")?
        .to_owned();
    cdp.attach(&page)?;
    resize(&cdp, settings.width, settings.height)?;

    Ok(Session {
        _chrome: chrome,
        cdp,
        refs: Refs::new(),
    })
}

/// Size the window so that the page inside it measures `width` by `height`.
///
/// Chrome's `--window-size` sizes the window with its frame on; a page that lays out at 1280 wants
/// 1280 of page. The frame's share is not known in advance, so the window is set once, the page is
/// asked what it got, and the difference is added. Two commands instead of one, and the person's
/// window stays a real window: no device emulation, so a window they drag or maximize afterwards is
/// laid out at the size they gave it, in every tab.
pub fn resize(cdp: &Cdp, width: u32, height: u32) -> Result<(), String> {
    let window = cdp.browser(
        "Browser.getWindowForTarget",
        json!({ "targetId": cdp.driving() }),
    )?;
    let id = window["windowId"]
        .as_u64()
        .ok_or("Chrome named no window for the tab")?;
    let bounds = |w: u32, h: u32| {
        cdp.browser(
            "Browser.setWindowBounds",
            json!({ "windowId": id, "bounds": { "width": w, "height": h, "windowState": "normal" } }),
        )
    };
    bounds(width, height)?;
    let measured = cdp.page(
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
        bounds(width + width.saturating_sub(w), height + height.saturating_sub(h))?;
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
