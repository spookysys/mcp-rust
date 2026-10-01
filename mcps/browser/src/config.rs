//! The programs this daemon runs, and the settings that decide how.
//!
//! One browser, started on the first tool call that needs it and kept for the life of the daemon, and
//! beside it any number of apps: an Electron or CEF program a person has named on the admin door, such
//! as JLCONE or Spotify, started by name and stopped by name. Every window of every running program is
//! a tab to the tools, so an agent names one the same way whichever program it belongs to.
//!
//! A tool asks for one tab by name or by Chrome's id, gets a shared handle, and the lock on the session
//! is let go before the tool does its work. So two agents in two tabs run at the same time, and a
//! `wait_for` in one never holds up a click in the other.
//!
//! Whether the browser's window is visible is worked out rather than assumed. A daemon started from a
//! graphical session should show its window, because that is how a person logs into a site by hand
//! and how they see what an agent is doing. A daemon on a machine with no display has no such choice,
//! and starting a visible Chrome there fails with a message about X. So the default follows the
//! environment, and a person who wants the other one says so on the admin door.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mcp::{Value, json, store, xdg};

use crate::cdp::{Cdp, Tab};
use crate::chrome::{self, Chrome, Launch};

/// The settings file, under `$XDG_CONFIG_HOME/mcp-browser/`.
const FILE: &str = "browser.json";

/// How long to wait for a started program to open its first window.
const FIRST_WINDOW: Duration = Duration::from_secs(15);

/// The name the browser goes by wherever a program is named: in a tab listing, and in `apps`.
pub const BROWSER: &str = "browser";

/// How the browser is started, and which apps a person has named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub binary: PathBuf,
    /// The profile directory: cookies, logins, extensions. It is the only copy of what a person has
    /// signed into here, so it is data, not cache.
    pub profile: PathBuf,
    pub headless: bool,
    pub width: u32,
    pub height: u32,
    /// By the name a tool starts each with. Sorted, so a listing is stable.
    pub apps: BTreeMap<String, App>,
}

/// An app a person has named: a program that speaks the DevTools Protocol and is not the browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    pub binary: PathBuf,
    /// Where the app keeps its data, so it starts signed in. An Electron app honours the flag; a CEF
    /// app may not, and then this only holds the note that lets the next start clean up.
    pub profile: PathBuf,
    pub headless: bool,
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
            apps: BTreeMap::new(),
        })
    }

    /// The app called `name`, or the error that says which apps there are.
    pub fn app(&self, name: &str) -> Result<&App, String> {
        self.apps.get(name).ok_or_else(|| {
            let known: Vec<&str> = self.apps.keys().map(String::as_str).collect();
            if known.is_empty() {
                format!("there is no app called `{name}`, and none is set up. `set_app` on the admin door adds one.")
            } else {
                format!(
                    "there is no app called `{name}`. The apps set up are: {}.",
                    known.join(", ")
                )
            }
        })
    }

    /// How to start the program called `name`, the browser included.
    fn launch(&self, name: &str) -> Result<Launch<'_>, String> {
        if name == BROWSER {
            return Ok(Launch {
                binary: &self.binary,
                profile: &self.profile,
                headless: self.headless,
                size: Some((self.width, self.height)),
            });
        }
        let app = self.app(name)?;
        Ok(Launch {
            binary: &app.binary,
            profile: &app.profile,
            headless: app.headless,
            size: None,
        })
    }
}

/// The settings, once read.
static SETTINGS: Mutex<Option<Settings>> = Mutex::new(None);
/// The running programs, and the tabs of each this daemon is attached to.
static SESSION: Mutex<Session> = Mutex::new(Session {
    programs: BTreeMap::new(),
});
/// A plain browser a person is signing in with, while one is open.
///
/// It and the browser in [`SESSION`] are never both filled: Chrome allows one process per profile, so
/// opening one closes the other. Which of the two is open decides what the page door can do.
static SIGNING_IN: Mutex<Option<Child>> = Mutex::new(None);

/// One program that is running: the process, the connection to it, and its tabs.
struct Running {
    /// Killed when this is dropped, which is what stops a window outliving the daemon.
    _chrome: Chrome,
    cdp: Arc<Cdp>,
    /// By Chrome's id. A tab the person opened by hand is not here until a tool names it.
    tabs: HashMap<String, Arc<Tab>>,
}

impl Running {
    /// Forget the tabs the person has closed, which stay here until something asks.
    fn prune(&mut self) {
        self.tabs.retain(|_, tab| !tab.gone());
    }

    fn keep(&mut self, tab: Tab) -> Arc<Tab> {
        let tab = Arc::new(tab);
        self.tabs.insert(tab.target.clone(), tab.clone());
        tab
    }

    /// Attach to the tab `target`, if this program has one by that id.
    fn attach(&mut self, program: &str, target: &str) -> Result<Option<Arc<Tab>>, String> {
        match self.cdp.attach(target) {
            Ok(mut tab) => {
                tab.app = program.to_owned();
                Ok(Some(self.keep(tab)))
            }
            Err(e) if e.contains("No target with given id") => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Every program that is running, by name. Sorted, so a tab listing is stable.
struct Session {
    programs: BTreeMap<String, Running>,
}

impl Session {
    /// Forget programs that have gone, and tabs that have.
    ///
    /// Liveness is the protocol, not the process: `alive` is false because the reader thread saw the
    /// connection end, which is the program itself saying so. A browser closed by the person, or gone
    /// with a crash, is a normal thing to find, and the next call that needs it starts it again.
    fn prune(&mut self) {
        self.programs.retain(|_, running| running.cdp.alive());
        for running in self.programs.values_mut() {
            running.prune();
        }
    }

    /// The program called `name`, starting it if it is not running.
    fn program(&mut self, name: &str) -> Result<&mut Running, String> {
        if !self.programs.contains_key(name) {
            // A sign-in window holds the browser's profile, so the automated browser cannot start
            // while one is open. An app has a profile of its own and starts as usual. Saying so
            // beats letting Chrome refuse, which reads as a fault in this daemon.
            if name == BROWSER && signing_in() {
                return Err(
                    "a sign-in window is open on the browser's profile right now, and Chrome \
                     allows one process per profile. The person must finish signing in and close \
                     that window before the browser can start. Tabs in the apps still work."
                        .to_owned(),
                );
            }
            let started = start(name)?;
            self.programs.insert(name.to_owned(), started);
        }
        Ok(self.programs.get_mut(name).expect("just inserted"))
    }

    /// The tab called `wanted`, by the name its opener gave it or by Chrome's id, in whichever
    /// running program has it. Attaches to it if this is the first time a tool names it.
    fn tab(&mut self, wanted: &str) -> Result<Arc<Tab>, String> {
        if let Some(tab) = self
            .programs
            .values()
            .flat_map(|running| running.tabs.values())
            .find(|tab| tab.target == wanted || tab.name.as_deref() == Some(wanted))
        {
            return Ok(tab.clone());
        }
        for (name, running) in self.programs.iter_mut() {
            if let Some(tab) = running.attach(name, wanted)? {
                return Ok(tab);
            }
        }
        Err(format!(
            "there is no tab `{wanted}`. Call `tabs` for the ones that are open; one that was open \
             may have been closed since, and a name belongs to the tab that `tabs` opened with it."
        ))
    }

    /// Every open tab of every running program, in the order each program lists them, with the
    /// program's name and the name a tool gave the tab.
    fn tabs(&self) -> Result<Vec<Value>, String> {
        let mut listed = Vec::new();
        for (name, running) in &self.programs {
            for page in pages(&running.cdp)? {
                let id = page["targetId"].as_str().unwrap_or_default();
                let mut tab = json!({
                    "tab": id,
                    "app": name,
                    "title": page["title"].as_str().unwrap_or_default(),
                    "url": page["url"].as_str().unwrap_or_default(),
                });
                if let Some(given) = running.tabs.get(id).and_then(|tab| tab.name.as_deref()) {
                    tab["name"] = json!(given);
                }
                listed.push(tab);
            }
        }
        Ok(listed)
    }
}

/// How the browser is started right now.
pub fn settings() -> Result<Settings, String> {
    let mut cached = mcp::lock(&SETTINGS, "the browser settings");
    if let Some(known) = cached.as_ref() {
        return Ok(known.clone());
    }
    let saved = store::load(&xdg::config("browser")?, FILE)?.unwrap_or(Value::Null);
    let settings = from_saved(&saved)?;
    *cached = Some(settings.clone());
    Ok(settings)
}

/// The settings a saved value names, starting from the ones a fresh install would have and letting the
/// file override each field it carries.
fn from_saved(saved: &Value) -> Result<Settings, String> {
    let mut settings = Settings::fresh()?;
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
    if let Some(apps) = saved.get("apps").and_then(Value::as_object) {
        for (name, app) in apps {
            // An app without both paths cannot be started, so it is not one.
            let path = |key: &str| app.get(key).and_then(Value::as_str).map(PathBuf::from);
            if let (Some(binary), Some(profile)) = (path("binary"), path("profile")) {
                settings.apps.insert(
                    name.clone(),
                    App {
                        binary,
                        profile,
                        headless: app
                            .get("headless")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    },
                );
            }
        }
    }
    Ok(settings)
}

/// The value the settings file holds for a settings.
fn as_saved(settings: &Settings) -> Value {
    let apps: serde_json::Map<String, Value> = settings
        .apps
        .iter()
        .map(|(name, app)| {
            (
                name.clone(),
                json!({
                    "binary": app.binary.display().to_string(),
                    "profile": app.profile.display().to_string(),
                    "headless": app.headless,
                }),
            )
        })
        .collect();
    json!({
        "binary": settings.binary.display().to_string(),
        "profile": settings.profile.display().to_string(),
        "headless": settings.headless,
        "width": settings.width,
        "height": settings.height,
        "apps": apps,
    })
}

/// Change the settings, and stop the browser if the change is one it cannot follow.
pub fn save(changed: impl FnOnce(&mut Settings)) -> Result<Settings, String> {
    let (settings, before) = store::update(&xdg::config("browser")?, FILE, |saved| {
        let mut settings = from_saved(saved)?;
        let before = settings.clone();
        changed(&mut settings);
        *saved = as_saved(&settings);
        *mcp::lock(&SETTINGS, "the browser settings") = Some(settings.clone());
        Ok((settings, before))
    })?;

    // Only a change the running browser cannot follow costs it its life.
    let same_browser = (&before.binary, &before.profile, before.headless)
        == (&settings.binary, &settings.profile, settings.headless);
    if !same_browser {
        quit(BROWSER);
    } else if (before.width, before.height) != (settings.width, settings.height) {
        // One window holds every tab of the browser, so any of its tabs will do to size it by.
        let _ = browser_tab().and_then(|tab| resize(&tab, settings.width, settings.height));
    }
    // An app whose settings changed is stopped too, so the next start uses them.
    for (name, app) in &before.apps {
        if settings.apps.get(name) != Some(app) {
            quit(name);
        }
    }
    Ok(settings)
}

/// Close every program that is open. The next page tool starts the browser again.
pub fn stop() {
    mcp::lock(&SESSION, "the browser session").programs.clear();
    if let Some(mut window) = mcp::lock(&SIGNING_IN, "the sign-in window").take() {
        chrome::stop_group(window.id());
        let _ = window.kill();
        let _ = window.wait();
    }
}

/// Stop one program, by name. Nothing happens if it is not running.
pub fn quit(name: &str) {
    mcp::lock(&SESSION, "the browser session")
        .programs
        .remove(name);
}

/// Start the program called `name` if it is not running, and answer whether it was already.
pub fn launch(name: &str) -> Result<bool, String> {
    settings()?.launch(name)?;
    let mut session = session()?;
    let was_running = session.programs.contains_key(name);
    session.program(name)?;
    Ok(!was_running)
}

/// Which programs are running, by name.
pub fn running() -> Vec<String> {
    let mut session = mcp::lock(&SESSION, "the browser session");
    session.prune();
    let mut names: Vec<String> = session.programs.keys().cloned().collect();
    names.sort();
    names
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
    quit(BROWSER);
    let window = chrome::plain(&settings.binary, &settings.profile, open)?;
    *mcp::lock(&SIGNING_IN, "the sign-in window") = Some(window);
    Ok(settings)
}

/// The session, with what has gone since the last call forgotten.
fn session() -> Result<std::sync::MutexGuard<'static, Session>, String> {
    let mut session = mcp::lock(&SESSION, "the browser session");
    session.prune();
    Ok(session)
}

/// The tab a tool was asked to work in.
///
/// Named, it is that tab, by the name its opener gave it or by Chrome's id, in whichever program has
/// it. Unnamed, it is the one tab that is open, and with several open the answer is a refusal that
/// lists them: guessing would put one agent's click into another agent's page. With nothing running
/// at all, the browser is started, so the first call of a fresh daemon meets a page.
pub fn tab(wanted: Option<&str>) -> Result<Arc<Tab>, String> {
    let mut session = session()?;
    if let Some(wanted) = wanted {
        return session.tab(wanted);
    }
    if session.programs.is_empty() {
        session.program(BROWSER)?;
    }
    let open = session.tabs()?;
    match open.as_slice() {
        [] => Err("nothing has a tab open. Open one with `tabs`.".to_owned()),
        [only] => session.tab(only["tab"].as_str().unwrap_or_default()),
        several => {
            let listed: Vec<String> = several
                .iter()
                .map(|tab| {
                    let id = tab["tab"].as_str().unwrap_or_default();
                    match tab["name"].as_str() {
                        Some(name) => format!("`{name}` ({id})"),
                        None => format!("`{id}` in {}", tab["app"].as_str().unwrap_or_default()),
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

/// Any tab of the browser, for a command that is about its window rather than a page.
fn browser_tab() -> Result<Arc<Tab>, String> {
    let mut session = session()?;
    let browser = session.program(BROWSER)?;
    let first = pages(&browser.cdp)?
        .first()
        .and_then(|page| page["targetId"].as_str())
        .ok_or("the browser has no tab")?
        .to_owned();
    if let Some(tab) = browser.tabs.get(&first) {
        return Ok(tab.clone());
    }
    browser
        .attach(BROWSER, &first)?
        .ok_or_else(|| "the browser's tab closed as it was asked for".to_owned())
}

/// Open a tab in the browser, starting it if need be, and attach to it under `name`.
pub fn open_tab(url: &str, name: Option<&str>) -> Result<Arc<Tab>, String> {
    let mut session = session()?;
    if let Some(name) = name
        && let Some(taken) = session
            .programs
            .values()
            .flat_map(|running| running.tabs.values())
            .find(|tab| tab.name.as_deref() == Some(name))
    {
        return Err(format!(
            "a tab called `{name}` is already open, at {}. Work in that one, or pick another name.",
            taken.target
        ));
    }
    let browser = session.program(BROWSER)?;
    let made = browser
        .cdp
        .browser("Target.createTarget", json!({ "url": url }))?;
    let target = made
        .get("targetId")
        .and_then(Value::as_str)
        .ok_or("the browser opened a tab without saying which")?;
    let mut tab = browser.cdp.attach(target)?;
    tab.app = BROWSER.to_owned();
    tab.name = name.map(str::to_owned);
    Ok(browser.keep(tab))
}

/// Close a tab, by name or by Chrome's id, in whichever program has it.
pub fn close_tab(wanted: &str) -> Result<String, String> {
    let mut session = session()?;
    let tab = session.tab(wanted)?;
    tab.browser("Target.closeTarget", json!({ "targetId": tab.target }))?;
    if let Some(running) = session.programs.get_mut(&tab.app) {
        running.tabs.remove(&tab.target);
    }
    Ok(tab.target.clone())
}

/// Every open tab of every running program.
pub fn tabs() -> Result<Vec<Value>, String> {
    session()?.tabs()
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

/// Start the program called `name`, connect to it, and attach to its first window.
fn start(name: &str) -> Result<Running, String> {
    let settings = settings()?;
    let launch = settings.launch(name)?;
    let chrome = Chrome::launch(&launch)?;
    match ready(name, &chrome, launch.size) {
        Ok((cdp, first)) => Ok(Running {
            _chrome: chrome,
            cdp,
            tabs: HashMap::from([(first.target.clone(), first)]),
        }),
        // A second instance of a program that allows one can open its port and still hand over to
        // the first and exit a moment later, so the failure shows up at any step here.
        Err(_) if chrome.open_elsewhere() => Err(format!(
            "{} is already open on the desktop, and it allows one instance. Close it there \
             first, then start it here again.",
            chrome.name()
        )),
        Err(e) => Err(e),
    }
}

/// Connect to a program that has just started, and attach to its first window.
fn ready(
    name: &str,
    chrome: &Chrome,
    size: Option<(u32, u32)>,
) -> Result<(Arc<Cdp>, Arc<Tab>), String> {
    let cdp = Arc::new(Cdp::connect("127.0.0.1", chrome.port, &chrome.path)?);
    let first = first_window(&cdp, name)?;
    let mut tab = cdp.attach(&first)?;
    tab.app = name.to_owned();
    let tab = Arc::new(tab);
    // Only the browser is sized. An app keeps the window size it chose, and an Electron app has no
    // `Browser.getWindowForTarget` at all: JLCONE showed that asking for the window is the one
    // command a start on it cannot survive.
    if let Some((width, height)) = size
        && sizable(&tab)?
    {
        resize(&tab, width, height)?;
    }
    Ok((cdp, tab))
}

/// The first window of a program that has just started.
///
/// Chrome has its first tab up by the time it names its port. An Electron app names the port first
/// and opens its window a moment later, so the first tab is waited for rather than demanded.
fn first_window(cdp: &Cdp, name: &str) -> Result<String, String> {
    let deadline = std::time::Instant::now() + FIRST_WINDOW;
    loop {
        if let Some(id) = pages(cdp)?
            .first()
            .and_then(|page| page["targetId"].as_str())
        {
            return Ok(id.to_owned());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("{name} started but opened no window"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether the running program lets its window be sized over the protocol.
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
        Ok(settings) => {
            let up = running();
            let apps: serde_json::Map<String, Value> = settings
                .apps
                .iter()
                .map(|(name, app)| {
                    (
                        name.clone(),
                        json!({
                            "binary": app.binary.display().to_string(),
                            "profile": app.profile.display().to_string(),
                            "running": up.contains(name),
                        }),
                    )
                })
                .collect();
            json!({
                "browser": settings.binary.display().to_string(),
                "profile": settings.profile.display().to_string(),
                "headless": settings.headless,
                "width": settings.width,
                "height": settings.height,
                // Whether the browser's window is up right now. Read from the session without
                // touching Chrome.
                "running": up.iter().any(|name| name == BROWSER),
                "apps": apps,
                // A person signing in by hand right now. The browser cannot start until they are
                // done, so the card says which of the two browsers has the profile.
                "signing_in": signing_in(),
            })
        }
        Err(e) => json!({ "problem": e }),
    }
}
