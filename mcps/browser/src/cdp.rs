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
//! command meant for a tab carries that tab's `sessionId`. [`Cdp::page`] adds it and [`Cdp::browser`]
//! does not, which is the whole of the difference.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mcp::{Value, json};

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

/// What Chrome said without being asked.
#[derive(Default)]
pub struct Events {
    console: Mutex<Vec<Line>>,
    /// Requests in the order they started, each under the id Chrome uses to report on it later.
    requests: Mutex<Vec<(String, Request)>>,
    dialog: Mutex<Option<Dialog>>,
    /// The file input behind the chooser the page last opened, by Chrome's id for the element. Only
    /// set while `upload` intercepts the chooser; see [`crate::act::upload`].
    chooser: Mutex<Option<i64>>,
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

/// A connection to one Chrome, and the tab it is driving.
pub struct Cdp {
    writer: Mutex<ws::Writer>,
    next_id: AtomicI64,
    waiting: Arc<Mutex<HashMap<i64, SyncSender<Value>>>>,
    /// The session [`Cdp::page`] commands carry, and the tab it belongs to. Empty until the first
    /// attach. Both are kept because they answer different questions: Chrome wants the session on a
    /// command, and a caller listing the tabs wants to know which tab that is.
    session: Mutex<(String, String)>,
    pub events: Arc<Events>,
    /// False once the reader has seen the connection end, so a later command fails at once rather
    /// than waiting a minute for a reply that cannot come.
    alive: Arc<AtomicBool>,
}

impl Cdp {
    /// Open the connection and start the one thread that reads it.
    pub fn connect(host: &str, port: u16, path: &str) -> Result<Cdp, String> {
        let (writer, mut reader) = ws::connect(host, port, path)?;
        let waiting: Arc<Mutex<HashMap<i64, SyncSender<Value>>>> = Arc::default();
        let events: Arc<Events> = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));

        let (mine, theirs) = (waiting.clone(), events.clone());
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
                } else if let Some(method) = message.get("method").and_then(Value::as_str) {
                    theirs.record(method, message.get("params").unwrap_or(&Value::Null));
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
            session: Mutex::new((String::new(), String::new())),
            events,
            alive,
        })
    }

    /// Send a command to the browser itself, such as opening a tab.
    pub fn browser(&self, method: &str, params: Value) -> Result<Value, String> {
        self.send(method, params, None)
    }

    /// Send a command to the tab this connection is driving.
    ///
    /// A page showing an `alert` or a `confirm` has its renderer stopped, so it answers nothing until
    /// somebody presses a button. Every command sent to one would wait out the full minute and then
    /// fail with a timeout, which says nothing about what is wrong. So a dialog that is already open
    /// is refused here, at once, with the message that tells a caller what to do about it.
    pub fn page(&self, method: &str, params: Value) -> Result<Value, String> {
        let session = hold(&self.session, "the attached tab").0.clone();
        if session.is_empty() {
            return Err("no tab is attached yet".to_owned());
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
        self.send(method, params, Some(&session))
    }

    /// True while the connection to Chrome is still open. A tool checks it to tell "the browser died"
    /// from "that command failed".
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// Which tab commands go to now, by Chrome's id for it.
    pub fn driving(&self) -> String {
        hold(&self.session, "the attached tab").1.clone()
    }

    /// Drive `target` from now on, and switch on the events this backend reads.
    ///
    /// Every one of the five has to be asked for. Chrome sends no console line, no request, and no
    /// dialog until something enables that group, so a page opened without this looks silent whatever
    /// it does.
    pub fn attach(&self, target: &str) -> Result<(), String> {
        let reply = self.browser(
            "Target.attachToTarget",
            json!({ "targetId": target, "flatten": true }),
        )?;
        let session = reply
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or("Chrome attached to the tab without giving a session")?
            .to_owned();
        *hold(&self.session, "the attached tab") = (session, target.to_owned());
        // A page target and its main frame carry the same id, so this is how the records tell the
        // page itself from a frame inside it.
        self.events.frames_from(target);

        self.events.page_changed();
        for switch in [
            "Page.enable",
            "Runtime.enable",
            "Network.enable",
            "Log.enable",
            "DOM.enable",
        ] {
            self.page(switch, json!({}))?;
        }
        Ok(())
    }

    fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value, String> {
        if !self.alive() {
            return Err("the browser is not running any more".to_owned());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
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
            if method != UNBLOCK && self.events.dialog().is_some() {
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

impl Drop for Cdp {
    fn drop(&mut self) {
        hold(&self.writer, "the browser connection").close();
    }
}
