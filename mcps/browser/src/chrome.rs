//! The Chrome this daemon starts and owns.
//!
//! Or an Electron app: it is Chromium inside, takes the same two flags, writes the same port file,
//! and lists each of its windows as a page. `set_browser` with the app's binary is all it takes, and
//! `config::start` allows for the two ways it differs from Chrome: the first window comes a moment
//! after the port file, and there is no command to size it.
//!
//! One browser per daemon, started on the first tool call and killed when the daemon stops. That
//! follows from the same rule as everything else here: one daemon per user, so one browser per user.
//! An agent in one conversation and an agent in another share this window, which is what makes a login
//! done once stay done.
//!
//! The port is not chosen; Chrome is asked for any free one with `--remote-debugging-port=0` and
//! writes back which it took. A fixed port is a fight with whatever else on the machine wants it, and
//! it lets any other program on this machine drive the browser. Port 0 means the number is known only
//! to whoever can read the profile directory, which is this user.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::Settings;

/// How long to wait for Chrome to write its port file. A cold start with a large profile takes a few
/// seconds; longer than this and something is wrong that waiting will not fix.
const PATIENCE: Duration = Duration::from_secs(30);

/// Where a daemon records the browser it started, inside the profile that browser is using.
///
/// It is what lets the next launch find a browser this one left behind. In the profile rather than in
/// the state directory because the profile is the thing being fought over: one file beside the lock it
/// explains.
const PID_FILE: &str = "mcp-browser.pid";

/// A running Chrome, and how to reach its DevTools endpoint.
pub struct Chrome {
    child: Child,
    /// Kept so the record of this browser can be removed when it stops.
    profile: PathBuf,
    pub port: u16,
    /// The path part of the browser-level WebSocket URL, such as `/devtools/browser/<uuid>`.
    pub path: String,
}

impl Chrome {
    /// Start Chrome and wait until it says which port it took.
    pub fn launch(settings: &Settings) -> Result<Chrome, String> {
        let profile = &settings.profile;
        std::fs::create_dir_all(profile).map_err(|e| {
            format!(
                "cannot make the browser profile at {}: {e}",
                profile.display()
            )
        })?;

        // Anything the last daemon left running has to go before Chrome will start here at all.
        reclaim(profile);

        // A port file left by a previous Chrome would be read as this one's, and every command would
        // go to a port nothing is listening on any more.
        let port_file = profile.join("DevToolsActivePort");
        let _ = std::fs::remove_file(&port_file);

        let mut command = Command::new(&settings.binary);
        command
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.display()))
            // Chrome asks about being the default browser and about sending statistics on a fresh
            // profile. Nobody is watching this window when it starts, so nobody would answer.
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg(format!(
                "--window-size={},{}",
                settings.width, settings.height
            ))
            .arg("about:blank")
            .stdin(Stdio::null())
            // Chrome is talkative on stderr. It goes to the journal with the daemon's own records,
            // which is where a person looks when the browser will not start.
            .stdout(Stdio::null())
            // Its own process group, so one signal reaches the browser and every process it starts.
            // Chrome runs a zygote, a GPU process, and one renderer per tab, and killing the browser
            // alone leaves those behind.
            .process_group(0);
        if settings.headless {
            command.arg("--headless=new");
        }

        let child = command.spawn().map_err(|e| {
            format!(
                "cannot start {}: {e}. Set another browser with `set_browser` on the admin door.",
                settings.binary.display()
            )
        })?;
        // Written before the wait below, so a daemon that dies during a slow start still leaves the
        // note that lets the next one clean up.
        let _ = std::fs::write(profile.join(PID_FILE), child.id().to_string());

        let mut chrome = Chrome {
            child,
            profile: profile.clone(),
            port: 0,
            path: String::new(),
        };

        let (port, path) = chrome.wait_for_port(&port_file)?;
        chrome.port = port;
        chrome.path = path;
        Ok(chrome)
    }

    /// Wait for the two lines Chrome writes once its DevTools endpoint is listening.
    ///
    /// The file is the only answer Chrome gives. It holds the port on the first line and the browser's
    /// own WebSocket path on the second, so reading it is also what removes the need to ask over HTTP.
    fn wait_for_port(&mut self, port_file: &Path) -> Result<(u16, String), String> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            // A Chrome that has already exited will never write the file, and the exit code says more
            // than "timed out" would.
            if let Ok(Some(status)) = self.child.try_wait() {
                // Chrome allows one process per profile and stops rather than corrupt one. It is the
                // likeliest reason a launch fails here, and its own exit code says nothing, so the
                // lock file is what turns "it stopped" into something a person can act on.
                let held = port_file.with_file_name("SingletonLock").exists();
                return Err(if held {
                    "another Chrome is already using this profile, and Chrome allows only one. \
                     Close that window, or give this daemon a profile of its own with `set_browser` \
                     on the admin door."
                        .to_owned()
                } else {
                    format!(
                        "the browser stopped before it was ready, with {status}. The journal has \
                         what it printed."
                    )
                });
            }
            if let Ok(said) = std::fs::read_to_string(port_file) {
                let mut lines = said.lines();
                // Chrome writes the two lines separately, so a read can land between them.
                if let (Some(port), Some(path)) = (lines.next(), lines.next())
                    && let Ok(port) = port.trim().parse::<u16>()
                    && !path.trim().is_empty()
                {
                    return Ok((port, path.trim().to_owned()));
                }
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                return Err(format!(
                    "the browser did not open its DevTools port within {} seconds",
                    PATIENCE.as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Chrome {
    /// Stop the browser with the daemon.
    ///
    /// The whole group goes, not just the browser process: Chrome runs a zygote and a process per tab,
    /// and those would stay behind holding the profile. A window left behind is the failure this whole
    /// design exists to prevent, one level down.
    ///
    /// This does not run when the daemon is killed outright, because nothing in Rust does. That case
    /// is covered at the other end, by [`reclaim`] on the next launch.
    fn drop(&mut self) {
        kill_group(self.child.id());
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(self.profile.join(PID_FILE));
    }
}

/// Kill a browser this daemon started and did not get to stop.
///
/// A daemon killed outright - `systemctl kill`, the out-of-memory killer, a power cut - runs no
/// destructor, so its Chrome keeps running and keeps holding the profile. The next launch then fails
/// with Chrome's own refusal, which reads as a bug in this daemon and is not one. So a launch begins
/// by clearing up after the launch before it.
///
/// Only a process that is certainly ours is killed, and the test is deliberately strict: it has to be
/// the pid we wrote down, and its command line has to name both this profile and the debugging port
/// that only we ask for. A person's own Chrome has neither, and a pid that has since been reused for
/// something else has neither. Killing a window somebody was working in would be far worse than
/// failing to start.
fn reclaim(profile: &Path) {
    let record = profile.join(PID_FILE);
    let pid = std::fs::read_to_string(&record)
        .ok()
        .and_then(|said| said.trim().parse::<u32>().ok());
    let Some(pid) = pid else {
        let _ = std::fs::remove_file(&record);
        return;
    };

    let arguments = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let arguments = String::from_utf8_lossy(&arguments).replace('\0', " ");
    let ours = arguments.contains("--remote-debugging-port=0")
        && arguments.contains(&profile.display().to_string());
    if ours {
        kill_group(pid);
        // Chrome gives up the profile as it goes, and the launch about to happen needs that done.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && Path::new(&format!("/proc/{pid}")).exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = std::fs::remove_file(&record);
}

/// Kill every process in the group `pid` leads.
///
/// Through `kill` rather than through a signal sent from here, because sending one to a group needs
/// `libc` and this workspace does not build it. `kill` is on every machine that has a shell, and this
/// is the same trade `mcp::secret` makes when it reaches the keyring through `secret-tool`.
fn kill_group(pid: u32) {
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{pid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Start the browser with nothing attached, so a person can sign into a site by hand.
///
/// No debugging port and no automation switches: what starts here is an ordinary Chrome, because that
/// is the whole point. A site that refuses an automated browser - Google refuses its own sign-in page
/// to one - sees a browser with nothing to refuse. The person signs in, closes the window, and the
/// session is in the profile for the automated browser to find.
///
/// This is not a way around anybody's decision. The sign-in is done by a person, in a real browser,
/// and what the automation inherits afterwards is an ordinary session.
///
/// Nothing is written to the pid file and [`reclaim`] never touches this window, for the reason
/// `reclaim` exists: we only kill what we can prove is ours, and a browser with no debugging port is
/// indistinguishable from the one the person opened themselves. A window left open holds the profile,
/// and the launch that meets it says so in words.
pub fn plain(settings: &Settings, open: &str) -> Result<Child, String> {
    let profile = &settings.profile;
    std::fs::create_dir_all(profile).map_err(|e| {
        format!(
            "cannot make the browser profile at {}: {e}",
            profile.display()
        )
    })?;
    reclaim(profile);

    Command::new(&settings.binary)
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg(open)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", settings.binary.display()))
}

/// Kill every process in the group `pid` leads. Public so the sign-in window can be closed the same
/// way the automated one is.
pub fn stop_group(pid: u32) {
    kill_group(pid);
}

/// Where Chrome is, if this machine has one.
///
/// Checked in the order a person would want: the stable build first, then canary, which somebody has
/// usually installed on purpose and alongside.
pub fn found() -> Option<PathBuf> {
    ["google-chrome", "chromium", "google-chrome-canary"]
        .iter()
        .map(|name| PathBuf::from("/usr/bin").join(name))
        .find(|path| path.exists())
}
