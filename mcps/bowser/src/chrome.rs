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
//! says which it took. A fixed port is a fight with whatever else on the machine wants it, and it lets
//! any other program on this machine drive the browser. Port 0 means the number is known only to
//! whoever can read the program's stderr, which is this daemon.
//!
//! The answer is read from stderr, where every Chromium prints one line, `DevTools listening on
//! ws://...`. Chrome also writes a `DevToolsActivePort` file into its profile, and that was read
//! before, but a CEF app such as Spotify ignores `--user-data-dir` and writes the file into a directory
//! of its own choosing. The stderr line is the one answer every one of them gives.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};

/// What to start, and how.
pub struct Launch<'a> {
    pub binary: &'a Path,
    /// Passed as `--user-data-dir`. Chrome and Electron keep their profile there; the pid file this
    /// daemon writes goes there whatever the program does with the flag.
    pub profile: &'a Path,
    pub headless: bool,
    /// The window size, and with it a blank first page. A browser gets both; an app gets neither,
    /// because it opens its own windows at the size it chose.
    pub size: Option<(u32, u32)>,
}

/// How long to wait for the program to say which port it took. A cold start with a large profile takes
/// a few seconds; longer than this and something is wrong that waiting will not fix.
const PATIENCE: Duration = Duration::from_secs(30);

/// What every Chromium prints to stderr once its DevTools endpoint is listening.
const LISTENING: &str = "DevTools listening on ws://";

/// Where a daemon records the browser it started, inside the profile that browser is using.
///
/// It is what lets the next launch find a browser this one left behind. In the profile rather than in
/// the state directory because the profile is the thing being fought over: one file beside the lock it
/// explains.
const PID_FILE: &str = "mcp-bowser.pid";

/// A running Chrome, and how to reach its DevTools endpoint.
pub struct Chrome {
    child: Child,
    /// The program's file name, for a message about it.
    binary: PathBuf,
    /// Kept so the record of this browser can be removed when it stops.
    profile: PathBuf,
    pub port: u16,
    /// The path part of the browser-level WebSocket URL, such as `/devtools/browser/<uuid>`.
    pub path: String,
}

impl Chrome {
    /// Start Chrome and wait until it says which port it took.
    pub fn launch(launch: &Launch) -> Result<Chrome, String> {
        let profile = launch.profile;
        std::fs::create_dir_all(profile).map_err(|e| {
            format!(
                "cannot make the browser profile at {}: {e}",
                profile.display()
            )
        })?;

        // Anything the last daemon left running has to go before Chrome will start here at all.
        reclaim(profile);

        let mut command = Command::new(launch.binary);
        command
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.display()))
            // Chrome asks about being the default browser and about sending statistics on a fresh
            // profile. Nobody is watching this window when it starts, so nobody would answer.
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // Read for the one line that names the port, then passed on to the journal with the
            // daemon's own records, which is where a person looks when the browser will not start.
            .stderr(Stdio::piped())
            // Its own process group, so one signal reaches the browser and every process it starts.
            // Chrome runs a zygote, a GPU process, and one renderer per tab, and killing the browser
            // alone leaves those behind.
            .process_group(0);
        if let Some((width, height)) = launch.size {
            command
                .arg(format!("--window-size={width},{height}"))
                .arg("about:blank");
        }
        if launch.headless {
            command.arg("--headless=new");
        }

        let mut child = command.spawn().map_err(|e| {
            format!(
                "cannot start {}: {e}. Set another program with `set_app`, or with `set_browser` \
                 on the admin door.",
                launch.binary.display()
            )
        })?;
        // Written before the wait below, so a daemon that dies during a slow start still leaves the
        // note that lets the next one clean up.
        let _ = std::fs::write(profile.join(PID_FILE), child.id().to_string());
        let announced = relay(
            child
                .stderr
                .take()
                .ok_or("the program's stderr was not piped")?,
        );

        let mut chrome = Chrome {
            child,
            binary: launch.binary.to_path_buf(),
            profile: profile.to_path_buf(),
            port: 0,
            path: String::new(),
        };

        let (port, path) = chrome.wait_for_port(&announced)?;
        chrome.port = port;
        chrome.path = path;
        Ok(chrome)
    }

    /// The program's file name, which is how a message names it.
    pub fn name(&self) -> String {
        self.binary
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.binary.display().to_string())
    }

    /// Whether another instance of this program is running outside the group we started.
    ///
    /// The usual reason a start fails: Chrome and every app here allow one instance per data
    /// directory, and the second hands over to the first and exits. Some do so before they open
    /// their port and some a moment after, so the start path asks this whichever way it failed.
    pub fn open_elsewhere(&self) -> bool {
        open_elsewhere(&self.name(), self.child.id())
    }

    /// Wait for the program to say which port it took.
    fn wait_for_port(
        &mut self,
        announced: &Receiver<(u16, String)>,
    ) -> Result<(u16, String), String> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            // A program that has failed will never say, and the exit code says more than "timed
            // out" would. An exit with status 0 is not that: Spotify's launcher is a script that
            // starts the real program in the background and exits at once, and the real program
            // still holds the pipe, so its line is still on the way.
            if let Ok(Some(status)) = self.child.try_wait()
                && !status.success()
            {
                return Err(format!(
                    "{} stopped before it was ready, with {status}. The journal has what it \
                     printed.",
                    self.name()
                ));
            }
            match announced.recv_timeout(Duration::from_millis(20)) {
                Ok(found) => return Ok(found),
                // Every holder of the pipe has closed it without the line, so nothing will say. The
                // usual reason is a second instance: Chrome and every app here allow one per data
                // directory, and the second hands over to the first and exits with status 0. Chrome
                // leaves a lock file that says so; an app is recognised by a process of the same
                // name that is not ours.
                Err(RecvTimeoutError::Disconnected) => {
                    let name = self.name();
                    return Err(if self.profile.join("SingletonLock").exists() {
                        "another Chrome is already using this profile, and Chrome allows only one. \
                         Close that window, or give this daemon a profile of its own with \
                         `set_browser` on the admin door."
                            .to_owned()
                    } else if self.open_elsewhere() {
                        format!(
                            "{name} is already open on the desktop, and it allows one instance. \
                             Close it there first, then start it here again."
                        )
                    } else {
                        format!(
                            "{name} stopped before it opened its DevTools port. The journal has \
                             what it printed."
                        )
                    });
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                return Err(format!(
                    "the browser did not open its DevTools port within {} seconds",
                    PATIENCE.as_secs()
                ));
            }
        }
    }
}

/// Pass the program's stderr on to ours, and send back the port and path from the one line that
/// names them.
///
/// A thread, because the program keeps printing for as long as it runs and somebody has to keep
/// reading, or the pipe fills and the program blocks on its next line. The thread ends when the
/// program closes its stderr, which is when it exits.
fn relay(stderr: std::process::ChildStderr) -> Receiver<(u16, String)> {
    let (tx, rx) = sync_channel(1);
    std::thread::spawn(move || {
        let mut tx = Some(tx);
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some(rest) = line.trim().strip_prefix(LISTENING)
                && let Some(sender) = tx.take()
            {
                // `127.0.0.1:44465/devtools/browser/<uuid>`: the port up to the first slash, the
                // path from it.
                let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
                if let Some(port) = host.rsplit(':').next().and_then(|p| p.parse().ok()) {
                    let _ = sender.send((port, path.to_owned()));
                }
            }
            let mut ours = std::io::stderr().lock();
            let _ = writeln!(ours, "{line}");
        }
    });
    rx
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
/// Only a group that is certainly ours is killed, and the test is deliberately strict: it has to be
/// the group we wrote down, and a process in it has to have a command line that names both this
/// profile and the debugging port that only we ask for. A person's own Chrome has neither, and a
/// group id that has since been reused for something else has neither. Killing a window somebody
/// was working in would be far worse than failing to start.
///
/// The group, not the pid we wrote down: that pid is the process we started, and for Spotify that
/// is a launcher script that has long since exited, while the program it started lives on in the
/// same group.
fn reclaim(profile: &Path) {
    let record = profile.join(PID_FILE);
    let group = std::fs::read_to_string(&record)
        .ok()
        .and_then(|said| said.trim().parse::<u32>().ok());
    let Some(group) = group else {
        let _ = std::fs::remove_file(&record);
        return;
    };

    let marker = profile.display().to_string();
    let ours = || {
        in_group(group).into_iter().any(|pid| {
            let arguments = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let arguments = String::from_utf8_lossy(&arguments).replace('\0', " ");
            arguments.contains("--remote-debugging-port=0") && arguments.contains(&marker)
        })
    };
    if ours() {
        kill_group(group);
        // Chrome gives up the profile as it goes, and the launch about to happen needs that done.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !in_group(group).is_empty() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = std::fs::remove_file(&record);
}

/// Whether a program called `name` is running outside the group `ours` leads.
///
/// By file name, because Spotify's launcher is a script and the program it starts has another path.
/// A process that is not a Chromium may share the name; the message this feeds says "already open",
/// which then still tells the person where to look.
fn open_elsewhere(name: &str, ours: u32) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    let mine = in_group(ours);
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| !mine.contains(pid))
        .any(|pid| {
            let arguments = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let first = arguments
                .split(|byte| *byte == 0)
                .next()
                .unwrap_or_default();
            Path::new(String::from_utf8_lossy(first).as_ref())
                .file_name()
                .is_some_and(|program| program == name)
        })
}

/// The processes in the group `group` leads, read from `/proc`.
fn in_group(group: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            // The fifth field of `stat` is the group. The second is the name in parentheses and may
            // hold spaces, so the fields are counted from after its closing one.
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| {
                    let after = &stat[stat.rfind(')')? + 1..];
                    after.split_whitespace().nth(2)?.parse::<u32>().ok()
                })
                == Some(group)
        })
        .collect()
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
pub fn plain(binary: &Path, profile: &Path, open: &str) -> Result<Child, String> {
    std::fs::create_dir_all(profile).map_err(|e| {
        format!(
            "cannot make the browser profile at {}: {e}",
            profile.display()
        )
    })?;
    reclaim(profile);

    Command::new(binary)
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg(open)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", binary.display()))
}

/// Kill every process in the group `pid` leads. Public so the sign-in window can be closed the same
/// way the automated one is.
pub fn stop_group(pid: u32) {
    kill_group(pid);
}

/// Where Chrome is, if this machine has one.
///
/// Checked in the order a person would want: the stable build first, then canary, which somebody has
/// usually installed on purpose and alongside. `chromium-browser` is the name Fedora's `chromium`
/// package installs.
pub fn found() -> Option<PathBuf> {
    [
        "google-chrome",
        "chromium",
        "chromium-browser",
        "google-chrome-canary",
    ]
    .iter()
    .map(|name| PathBuf::from("/usr/bin").join(name))
    .find(|path| path.exists())
}
