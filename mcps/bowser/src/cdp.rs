//! The Chrome DevTools Protocol: commands out, replies and events back.
//!
//! One WebSocket carries everything. A command is JSON with an `id`, and its reply carries the same
//! `id` back; anything with no `id` is an event Chrome sent because something happened. Both arrive on
//! the same wire in any order, so one thread reads and sorts: a reply goes to whoever is waiting for
//! that id, and an event goes into [`Events`], where a tool reads it later.
//!
//! This is why there is no Playwright here. Playwright is a Node library that speaks this protocol and
//! puts its own ideas on top; the protocol itself is JSON over a socket, which is what this workspace
//! speaks anyway. What Playwright adds, and what this has to write for itself, is the accessibility
//! snapshot in [`crate::snapshot`] and the waiting before a click in [`crate::act`].
//!
//! A page is reached through a session. Chrome calls the browser one thing and each tab another, and a
//! command meant for a tab carries that tab's `sessionId`. [`Tab::page`] adds it and [`Cdp::browser`]
//! does not, which is the whole of the difference. Several tabs can be attached at once, each with its
//! own session, and an event Chrome sends about a tab carries that session too, so the reader files it
//! under the tab it belongs to. That is what lets two agents work in two tabs at the same time without
//! one reading the other's console. A frame from another site inside a tab has a session of its own
//! too; see [`Frame`].

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mcp::{Value, json};

use crate::snapshot::Refs;
use crate::ws;

/// How long to wait for a reply before giving up on it.
///
/// Every command here is one round trip to a program on this machine, so a second would do for almost
/// all of them. It is a minute because `Page.navigate` is on this path, and a slow site is not a fault.
const PATIENCE: Duration = Duration::from_secs(60);

/// How often to look up from waiting for a reply, to see whether a dialog is what is holding it.
const GLANCE: Duration = Duration::from_millis(20);

/// The one command a page blocked on a dialog can still answer, because it is the one that unblocks it.
const UNBLOCK: &str = "Page.handleJavaScriptDialog";

/// How many console lines and network records to keep.
///
/// A page in a loop can print thousands. Keeping the newest and dropping the oldest means a long
/// session cannot grow without limit, and what a person asks about is almost always recent.
const KEEP: usize = 500;

/// Take one of this backend's locks, and stop the daemon if a panic has poisoned it.
///
/// `mcp::lock` is for a `static`, and these live inside a [`Cdp`], so the policy is applied here by
/// hand. It is the same policy: a poisoned lock means state that was half written, and there is no
/// earning that trust back.
fn hold<'a, T>(mutex: &'a Mutex<T>, name: &str) -> MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|_| mcp::poisoned(name))
}

/// One line the page printed, or one Chrome printed about the page.
#[derive(Clone)]
pub struct Line {
    pub level: String,
    pub text: String,
}

/// One request the page made.
#[derive(Clone)]
pub struct Request {
    pub method: String,
    pub url: String,
    pub kind: String,
    pub status: Option<u16>,
    /// Why it failed, when it did. A blocked or aborted request never gets a status at all.
    pub failed: Option<String>,
}

/// A dialog the page has opened and is waiting on.
#[derive(Clone)]
pub struct Dialog {
    pub kind: String,
    pub message: String,
}

/// What Chrome said about one tab without being asked.
#[derive(Default)]
pub struct Events {
    /// True once Chrome has detached from the tab, which is what closing it does. A command to a
    /// closed tab would fail with Chrome's words for it; this lets the tab say so in ours.
    gone: AtomicBool,
    console: Mutex<Vec<Line>>,
    /// Requests in the order they started, each under the id Chrome uses to report on it later.
    requests: Mutex<Vec<(String, Request)>>,
    dialog: Mutex<Option<Dialog>>,
    /// The file input behind the chooser the page last opened, by Chrome's id for the element. Only
    /// set while `upload` intercepts the chooser; see [`crate::act::upload`].
    chooser: Mutex<Option<i64>>,
    /// The session Chrome attached each frame from another site with, by the frame's id. Chrome
    /// attaches them on its own because [`Cdp::attach`] asks it to, and says so with an event.
    frames: Mutex<HashMap<String, String>>,
    /// The sessions of frames from other sites that have asked Chrome for their own such frames.
    /// Each asks once, at the first snapshot that reads it.
    asked: Mutex<HashSet<String>>,
    /// Chrome's id for the page load these records belong to, so one load is cleared for once and
    /// not twice. See [`Events::starting`].
    loader: Mutex<String>,
    /// The tab's own frame, so a frame inside it can be told from the page itself. Chrome gives a
    /// page target and its main frame the same id, which is where this comes from.
    main_frame: Mutex<String>,
}

impl Events {
    pub fn console(&self) -> Vec<Line> {
        hold(&self.console, "the console records").clone()
    }

    pub fn requests(&self) -> Vec<Request> {
        hold(&self.requests, "the network records")
            .iter()
            .map(|(_, request)| request.clone())
            .collect()
    }

    pub fn dialog(&self) -> Option<Dialog> {
        hold(&self.dialog, "the open dialog").clone()
    }

    /// The dialog has been answered, so the page is no longer waiting on it.
    pub fn dialog_closed(&self) {
        *hold(&self.dialog, "the open dialog") = None;
    }

    /// The file input whose chooser the page opened, if one did since the last `chooser_taken`.
    pub fn chooser(&self) -> Option<i64> {
        *hold(&self.chooser, "the file chooser")
    }

    /// Forget the chooser, so the next one seen is one that opened after this call.
    pub fn chooser_taken(&self) {
        *hold(&self.chooser, "the file chooser") = None;
    }

    /// Forget what the last page did.
    ///
    /// A console line from the page before is not something a person asking about this one wants, and
    /// keeping them would make "what errors are there" mean something different after every
    /// navigation.
    fn page_changed(&self) {
        hold(&self.console, "the console records").clear();
        hold(&self.requests, "the network records").clear();
        *hold(&self.dialog, "the open dialog") = None;
        *hold(&self.chooser, "the file chooser") = None;
    }

    /// Remember which frame is the page itself, rather than something the page embeds.
    fn frames_from(&self, target: &str) {
        *hold(&self.main_frame, "the tab's own frame") = target.to_owned();
    }

    /// A new page is loading: clear the records, unless this load already cleared them.
    ///
    /// Chrome announces one load twice over, and the two announcements are useful at different times.
    /// The document's own request comes first, which is the only moment at which that request can be
    /// kept; clearing at the second announcement instead threw away every page's own request, so
    /// `example.com` reported that it had asked for nothing. But a page with no request at all - a
    /// `data:` URL, `about:blank` - is announced only the second way, and without that the records of
    /// the page before it would stay.
    ///
    /// So both announcements come here, and the loader id says whether this load has been seen. It is
    /// the same id in both, and a different one for the next page.
    fn starting(&self, loader: &str) -> bool {
        if loader.is_empty() {
            return false;
        }
        let mut current = hold(&self.loader, "the page being loaded");
        if *current == loader {
            return false;
        }
        *current = loader.to_owned();
        drop(current);
        self.page_changed();
        true
    }

    fn say(&self, level: &str, text: String) {
        let mut lines = hold(&self.console, "the console records");
        if lines.len() >= KEEP {
            lines.remove(0);
        }
        lines.push(Line {
            level: level.to_owned(),
            text,
        });
    }

    /// File one event under the records it belongs to. Anything we do not read is ignored, which is
    /// most of what Chrome sends.
    fn record(&self, method: &str, params: &Value) {
        let text = |path: &str| {
            params
                .pointer(path)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        match method {
            "Target.attachedToTarget" if text("/targetInfo/type") == "iframe" => {
                hold(&self.frames, "the frames from other sites")
                    .insert(text("/targetInfo/targetId"), text("/sessionId"));
            }
            "Target.detachedFromTarget" => {
                let session = text("/sessionId");
                hold(&self.frames, "the frames from other sites").retain(|_, s| *s != session);
                hold(&self.asked, "the frames that asked").remove(&session);
            }
            // Only the main frame counts. A page full of iframes navigates them constantly, and
            // clearing the records for each one would empty them while the person watched.
            "Page.frameNavigated" if params.pointer("/frame/parentId").is_none() => {
                self.starting(&text("/frame/loaderId"));
            }
            "Runtime.consoleAPICalled" => {
                let level = text("/type");
                self.say(&level, said(params.get("args")));
            }
            "Runtime.exceptionThrown" => {
                let described = params
                    .pointer("/exceptionDetails/exception/description")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| text("/exceptionDetails/text"));
                self.say("error", described);
            }
            // Chrome's own record of what went wrong: a refused request, a policy that blocked a
            // script, a certificate. None of it reaches the page's own console.
            "Log.entryAdded" => {
                let level = text("/entry/level");
                let url = text("/entry/url");
                let line = text("/entry/text");
                self.say(
                    &level,
                    if url.is_empty() {
                        line
                    } else {
                        format!("{line} ({url})")
                    },
                );
            }
            "Network.requestWillBeSent" => {
                // A request whose id is also the loader id is some frame's own document. Only the
                // page's own frame starts a new page: an iframe loading is part of the page that is
                // already here, and treating it as a new one threw away everything above it,
                // starting with the page's own request.
                let loader = text("/loaderId");
                let mine = hold(&self.main_frame, "the tab's own frame").clone();
                if text("/requestId") == loader && text("/frameId") == mine {
                    self.starting(&loader);
                }
                let mut records = hold(&self.requests, "the network records");
                if records.len() >= KEEP {
                    records.remove(0);
                }
                records.push((
                    text("/requestId"),
                    Request {
                        method: text("/request/method"),
                        url: text("/request/url"),
                        kind: text("/type"),
                        status: None,
                        failed: None,
                    },
                ));
            }
            "Network.responseReceived" => {
                let status = params
                    .pointer("/response/status")
                    .and_then(Value::as_u64)
                    .map(|status| status as u16);
                self.amend(&text("/requestId"), |request| request.status = status);
            }
            "Network.loadingFailed" => {
                let why = text("/errorText");
                self.amend(&text("/requestId"), |request| {
                    request.failed = Some(why.clone());
                });
            }
            "Page.javascriptDialogOpening" => {
                *hold(&self.dialog, "the open dialog") = Some(Dialog {
                    kind: text("/type"),
                    message: text("/message"),
                });
            }
            "Page.fileChooserOpened" => {
                *hold(&self.chooser, "the file chooser") =
                    params.pointer("/backendNodeId").and_then(Value::as_i64);
            }
            _ => {}
        }
    }

    /// Fill in what a later event said about a request that has already started.
    fn amend(&self, id: &str, change: impl FnOnce(&mut Request)) {
        let mut records = hold(&self.requests, "the network records");
        if let Some((_, request)) = records.iter_mut().find(|(known, _)| known == id) {
            change(request);
        }
    }
}

/// What `console.log` was called with, as one line.
///
/// Chrome sends each argument as a described object rather than as text: a string has a `value`, and
/// anything else has a `description` that reads the way it does in DevTools.
fn said(args: Option<&Value>) -> String {
    let Some(args) = args.and_then(Value::as_array) else {
        return String::new();
    };
    args.iter()
        .map(|arg| match arg.get("value") {
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
            None => arg
                .get("description")
                .or_else(|| arg.get("unserializableValue"))
                .and_then(Value::as_str)
                .unwrap_or("undefined")
                .to_owned(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A connection to one Chrome.
pub struct Cdp {
    writer: Mutex<ws::Writer>,
    next_id: AtomicI64,
    waiting: Arc<Mutex<HashMap<i64, SyncSender<Value>>>>,
    /// The records of each attached tab, under the session id Chrome puts on that tab's events.
    attached: Arc<Mutex<HashMap<String, Arc<Events>>>>,
    /// False once the reader has seen the connection end, so a later command fails at once rather
    /// than waiting a minute for a reply that cannot come.
    alive: Arc<AtomicBool>,
}

/// One tab this daemon is attached to.
///
/// Everything a tool needs to work in one tab while another tool works in another: the session its
/// commands carry, the records Chrome sent about it, and the handles the last snapshot of it handed
/// out. Nothing here is shared between tabs, so a snapshot in one never invalidates a handle in the
/// other.
pub struct Tab {
    cdp: Arc<Cdp>,
    session: String,
    /// Chrome's id for the tab.
    pub target: String,
    /// Which program the tab belongs to: the browser, or an app by its name.
    pub app: String,
    /// What the caller that opened the tab called it, so it can name the tab by that instead of by
    /// Chrome's id. Chrome has no such thing: a tab's title is the page's, and changes with the page.
    pub name: Option<String>,
    pub events: Arc<Events>,
    /// The handles the last snapshot handed out. Cleared whenever the page changes under them.
    pub refs: Mutex<Refs>,
}

/// A frame inside a tab: what an iframe shows.
///
/// An element in a frame gives its place in the frame's own terms, so a point inside it is moved by
/// where its iframe sits in the page before the mouse goes there. A frame from the same site is
/// reached through the session of the page around it. Chrome runs a frame from another site in a
/// process of its own, and that one is reached through a session of its own. Chrome makes that
/// session and ends it, so a handle into a frame that has gone fails with Chrome's words for that.
pub struct Frame {
    session: String,
    /// The frame this one sits in, or `None` when it sits in the page.
    pub parent: Option<Arc<Frame>>,
    /// The iframe element that holds this frame, as its parent knows it.
    pub iframe: i64,
}

impl Cdp {
    /// Open the connection and start the one thread that reads it.
    pub fn connect(host: &str, port: u16, path: &str) -> Result<Cdp, String> {
        let (writer, mut reader) = ws::connect(host, port, path)?;
        let waiting: Arc<Mutex<HashMap<i64, SyncSender<Value>>>> = Arc::default();
        let attached: Arc<Mutex<HashMap<String, Arc<Events>>>> = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));

        let (mine, tabs) = (waiting.clone(), attached.clone());
        let ended = alive.clone();
        std::thread::spawn(move || {
            while let Ok(Some(text)) = reader.next() {
                let Ok(message) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(id) = message.get("id").and_then(Value::as_i64) {
                    if let Some(waiter) = hold(&mine, "the waiting commands").remove(&id) {
                        let _ = waiter.try_send(message);
                    }
                    continue;
                }
                let Some(method) = message.get("method").and_then(Value::as_str) else {
                    continue;
                };
                let params = message.get("params").unwrap_or(&Value::Null);
                // An event about a tab carries that tab's session; one about the browser carries
                // none. The one browser event read here is Chrome letting go of a tab, which is how a
                // tab the person closed stops answering in Chrome's words and starts answering in ours.
                if let Some(session) = message.get("sessionId").and_then(Value::as_str) {
                    let tab = hold(&tabs, "the attached tabs").get(session).cloned();
                    if let Some(tab) = tab {
                        tab.record(method, params);
                        // A frame from another site reports on a session of its own: a file
                        // chooser it opens, and the frames from other sites inside it. What it
                        // reports belongs to the tab it is in.
                        let child = params.get("sessionId").and_then(Value::as_str);
                        match (method, child) {
                            ("Target.attachedToTarget", Some(child)) => {
                                hold(&tabs, "the attached tabs").insert(child.to_owned(), tab);
                            }
                            ("Target.detachedFromTarget", Some(child)) => {
                                hold(&tabs, "the attached tabs").remove(child);
                            }
                            _ => {}
                        }
                    }
                } else if method == "Target.detachedFromTarget"
                    && let Some(session) = params.get("sessionId").and_then(Value::as_str)
                    && let Some(tab) = hold(&tabs, "the attached tabs").remove(session)
                {
                    tab.gone.store(true, Ordering::Relaxed);
                }
            }
            // The connection has ended, so no reply will ever arrive. Waking everyone waiting turns a
            // browser that died into an error on the next call instead of a minute of silence.
            ended.store(false, Ordering::Relaxed);
            for (_, waiter) in hold(&mine, "the waiting commands").drain() {
                let _ = waiter.try_send(json!({ "error": { "message": "the browser has gone" } }));
            }
        });

        Ok(Cdp {
            writer: Mutex::new(writer),
            next_id: AtomicI64::new(0),
            waiting,
            attached,
            alive,
        })
    }

    /// Send a command to the browser itself, such as opening a tab.
    pub fn browser(&self, method: &str, params: Value) -> Result<Value, String> {
        self.send(method, params, None)
    }

    /// True while the connection to Chrome is still open. A tool checks it to tell "the browser died"
    /// from "that command failed".
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// Attach to `target`, and switch on the events this backend reads.
    ///
    /// Every one of the five has to be asked for. Chrome sends no console line, no request, and no
    /// dialog until something enables that group, so a page opened without this looks silent whatever
    /// it does.
    pub fn attach(self: &Arc<Cdp>, target: &str) -> Result<Tab, String> {
        let reply = self.browser(
            "Target.attachToTarget",
            json!({ "targetId": target, "flatten": true }),
        )?;
        let session = reply
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or("Chrome attached to the tab without giving a session")?
            .to_owned();
        let events: Arc<Events> = Arc::default();
        // A page target and its main frame carry the same id, so this is how the records tell the
        // page itself from a frame inside it.
        events.frames_from(target);
        hold(&self.attached, "the attached tabs").insert(session.clone(), events.clone());

        let tab = Tab {
            cdp: self.clone(),
            session,
            target: target.to_owned(),
            app: String::new(),
            name: None,
            events,
            refs: Mutex::new(Refs::new()),
        };
        for switch in [
            "Page.enable",
            "Runtime.enable",
            "Network.enable",
            "Log.enable",
            "DOM.enable",
        ] {
            tab.page(switch, json!({}))?;
        }
        // Chrome keeps a frame from another site out of the target list unless the page asks to be
        // given its frames. Then it attaches each one, and `Events` records the session.
        tab.page(
            "Target.setAutoAttach",
            json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }),
        )?;
        Ok(tab)
    }

    /// Send a command, to the browser or through a session of `tab`. A dialog in that tab ends the
    /// wait, whichever of its sessions the command went to.
    fn send(&self, method: &str, params: Value, to: Option<(&Tab, &str)>) -> Result<Value, String> {
        if !self.alive() {
            return Err("the browser is not running any more".to_owned());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some((_, session)) = to {
            message["sessionId"] = json!(session);
        }

        // The waiter is registered before the command goes out. Registering after would lose the
        // reply to a command Chrome answered immediately.
        let (tx, rx) = sync_channel(1);
        hold(&self.waiting, "the waiting commands").insert(id, tx);
        if let Err(e) = hold(&self.writer, "the browser connection").send(&message.to_string()) {
            hold(&self.waiting, "the waiting commands").remove(&id);
            return Err(e);
        }

        // Not one long wait, because the command may be the very thing that stopped the page: a click
        // whose handler calls `alert` blocks the renderer before Chrome answers the click. Waiting the
        // full minute for a reply that cannot come would turn a dialog into a timeout.
        let deadline = Instant::now() + PATIENCE;
        let reply = loop {
            match rx.recv_timeout(GLANCE) {
                Ok(reply) => break reply,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("the browser has gone".to_owned());
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            if method != UNBLOCK && to.is_some_and(|(tab, _)| tab.events.dialog().is_some()) {
                // The command went out and the page put a dialog up in front of it. There is nothing
                // to report about the command itself, and the dialog is reported by whoever asked.
                hold(&self.waiting, "the waiting commands").remove(&id);
                return Ok(Value::Null);
            }
            if Instant::now() >= deadline {
                hold(&self.waiting, "the waiting commands").remove(&id);
                return Err(format!(
                    "the browser did not answer {method} within {} seconds",
                    PATIENCE.as_secs()
                ));
            }
        };
        if let Some(said) = reply.pointer("/error/message").and_then(Value::as_str) {
            return Err(format!("{method}: {said}"));
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }
}

impl Tab {
    /// Send a command to the browser itself, such as listing the tabs.
    pub fn browser(&self, method: &str, params: Value) -> Result<Value, String> {
        self.cdp.browser(method, params)
    }

    /// Send a command to this tab.
    ///
    /// A page showing an `alert` or a `confirm` has its renderer stopped, so it answers nothing until
    /// somebody presses a button. Every command sent to one would wait out the full minute and then
    /// fail with a timeout, which says nothing about what is wrong. So a dialog that is already open
    /// is refused here, at once, with the message that tells a caller what to do about it.
    pub fn page(&self, method: &str, params: Value) -> Result<Value, String> {
        self.inside(None, method, params)
    }

    /// Send a command to the page, or to a frame inside it.
    pub fn inside(
        &self,
        frame: Option<&Frame>,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        if self.gone() {
            return Err(format!(
                "the tab `{}` has been closed. List the tabs and work in one that is open.",
                self.target
            ));
        }
        if method != UNBLOCK
            && let Some(waiting) = self.events.dialog()
        {
            return Err(format!(
                "the page is waiting on a {} that says \"{}\", and answers nothing until it is dealt \
                 with. Call `handle_dialog` first.",
                waiting.kind, waiting.message
            ));
        }
        let session = frame.map_or(&self.session, |frame| &frame.session);
        self.cdp.send(method, params, Some((self, session)))
    }

    /// The frame with Chrome's id `id`, shown by the iframe element `iframe` inside `parent`.
    pub fn frame(&self, id: &str, parent: Option<Arc<Frame>>, iframe: i64) -> Arc<Frame> {
        let own = hold(&self.events.frames, "the frames from other sites")
            .get(id)
            .cloned();
        // A frame from another site asks for the frames from other sites inside it, as the tab did
        // in `Cdp::attach`. Chrome attaches those before it answers, so the next level of the
        // snapshot finds them. It also turns on its page events, because Chrome reports a file
        // chooser that the frame opens only there.
        if let Some(session) = &own
            && hold(&self.events.asked, "the frames that asked").insert(session.clone())
        {
            let _ = self
                .cdp
                .send("Page.enable", json!({}), Some((self, session)));
            let _ = self.cdp.send(
                "Target.setAutoAttach",
                json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }),
                Some((self, session)),
            );
        }
        let session = own.unwrap_or_else(|| {
            parent
                .as_ref()
                .map_or(&self.session, |parent| &parent.session)
                .clone()
        });
        Arc::new(Frame {
            session,
            parent,
            iframe,
        })
    }

    /// Where the top left corner of a frame is in the page. A point that a frame gives in its own
    /// terms is moved by this before the mouse goes there.
    pub fn offset(&self, frame: Option<&Frame>) -> Result<(f64, f64), String> {
        let Some(frame) = frame else {
            return Ok((0.0, 0.0));
        };
        let parent = frame.parent.as_deref();
        let model = self.inside(
            parent,
            "DOM.getBoxModel",
            json!({ "backendNodeId": frame.iframe }),
        )?;
        // The content box is inside the iframe's border and padding, where the frame's own page starts.
        let at = |i: usize| {
            model
                .pointer(&format!("/model/content/{i}"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        };
        let (x, y) = self.offset(parent)?;
        Ok((x + at(0), y + at(1)))
    }

    /// True once Chrome has let go of this tab, which is what closing it does.
    pub fn gone(&self) -> bool {
        self.events.gone.load(Ordering::Relaxed)
    }

    /// The handles the last snapshot of this tab handed out.
    pub fn refs(&self) -> MutexGuard<'_, Refs> {
        hold(&self.refs, "the handles")
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        // Nobody holds this tab any more, so its records can go, with the sessions of its frames.
        // The tab itself stays open in the browser; a person may be looking at it.
        hold(&self.cdp.attached, "the attached tabs")
            .retain(|_, events| !Arc::ptr_eq(events, &self.events));
    }
}

impl Drop for Cdp {
    fn drop(&mut self) {
        hold(&self.writer, "the browser connection").close();
    }
}
