//! The listeners, one per [`Door`], and one connection handler per accepted connection.
//!
//! The socket decides what a connection may do. The door a connection arrived on is its tool list,
//! and that door is fixed by which socket accepted it. Nothing on the wire sets it, so there is no
//! extra handshake over MCP and nothing for a caller to claim. Permissions attach to the socket
//! file, so the doors can be locked apart from one another.
//!
//! Two start paths must both work. Normally the systemd `.socket` units hold the listeners and pass
//! them to the daemon at startup, so the daemon can sleep idle and wake on the first connection. The
//! daemon can also bind the paths itself. The tests use the second path and the units use the first.
//! Keep both working, or the error a client sees on connect starts to mislead the next person who reads it.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::io::FromRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;
use std::{env, fs, process, thread};

use serde_json::Value;

use crate::feature;
use crate::rpc;
use crate::subs::line;
use crate::{Door, Mcp, Pipe, PipeEnd, subs};

/// The most requests one connection may run at once. Normal use never approaches it. A
/// subscription does not count against it: `subscriptions/listen` registers and returns, so the
/// entry that keeps a page watching outlives the request thread. Past the limit, the daemon answers
/// a plain BUSY, rather than spawning threads without bound.
const MAX_INFLIGHT: usize = 64;

/// The most bytes one request may hold. A neighbour in this uid is trusted, but a page in a runaway
/// loop is a normal accident, and an uncapped `read_line` is how that becomes an out-of-memory. The
/// limit gives `read_until` a byte budget.
const MAX_LINE: u64 = 1 << 20;

/// The largest read buffer a connection keeps between requests. A request bigger than this is rare, so
/// its buffer is released rather than held for the life of the connection.
const KEEP: usize = 64 * 1024;

/// The name a bare door uses in `FileDescriptorName=`. Its socket has no suffix, but systemd still
/// needs a name to pass the descriptor under.
const MAIN_FD: &str = "main";

/// The exit code for a misconfigured daemon. The service units set `RestartPreventExitStatus=2`,
/// because a restart cannot cure a missing door and would only loop.
const MISCONFIGURED: i32 = 2;

const PARSE_ERROR: i32 = -32700;
const BUSY: i32 = -32000;
/// The code for a message a pipe's far end would not take. In the JSON-RPC server-error range with
/// `BUSY`, because the far server's trouble is not the caller's mistake.
const FAREND: i32 = -32001;

/// What a dispatcher knows about one connection: the door it arrived on, its registry id, and the
/// channel its writer thread drains. The door is the tool list, and the kernel fixed it by accepting
/// on one socket, so no message can change it.
///
/// It is built here, once per connection, because this is the only place that has all three.
#[derive(Clone)]
pub(crate) struct Session {
    pub door: &'static Door,
    pub id: u64,
    pub tx: mpsc::Sender<Vec<u8>>,
}

/// The argument that makes a daemon print its doors instead of serving them.
const DOORS_ARG: &str = "--doors";

/// Print one line per declared door, then exit: the file descriptor name, the socket and unit stem,
/// the tools whose every call the client must put to the person (comma-joined, may be empty), and the
/// `Description=` for its unit, separated by tabs.
///
/// This is the contract `xtask` reads. Tabs, because a description holds spaces and `xtask` has no
/// dependencies to parse anything richer with; the description is the last field, so its own tabs
/// cannot shift the ones before it. The doors are validated first, so a backend that declares the
/// same door twice reports that here rather than at the first connection.
fn describe<T: Mcp>() -> ! {
    let doors = declared::<T>().unwrap_or_else(|e| fatal::<T>(&e, MISCONFIGURED));
    for door in doors {
        let confirming: Vec<&str> = door
            .tools
            .now()
            .iter()
            .filter(|tool| tool.confirm)
            .map(|tool| tool.name)
            .collect();
        println!(
            "{}\t{}\t{}\t{}",
            fd_name(door),
            door.stem(T::NAME),
            confirming.join(","),
            door.describes(T::NAME)
        );
    }
    process::exit(0)
}

/// A listener and the door it serves.
struct Bound {
    listener: UnixListener,
    door: &'static Door,
    /// The door's lock, held open for as long as this process serves the door. Empty when systemd passed
    /// the listener, because then systemd owns the socket and no second daemon can bind it.
    #[allow(
        dead_code,
        reason = "held for its lock; the kernel reads it, this code never does"
    )]
    lock: Option<File>,
}

/// One connection's in-flight slot, returned when the request thread ends however it ends.
///
/// Decrementing at the foot of the thread instead would skip a panic that escaped the dispatcher, and
/// the count would stay raised for the life of the connection. MAX_INFLIGHT of those and the connection
/// answers only BUSY while the daemon, the socket, and every other connection look healthy.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Tells [`serve`] that an accept loop has ended, and which door has gone quiet.
///
/// It reports from `Drop`, so a loop that panicked counts the same as one that returned.
struct Ended(&'static str, mpsc::Sender<&'static str>);

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.1.send(self.0);
    }
}

pub(crate) fn serve<T: Mcp>() -> ! {
    // The one argument a daemon reads, and it never starts one. `cargo xtask install` asks the binary
    // what doors it declares, then writes the units from the answer, so the `const DOORS` in the
    // backend is the only place a door is named. Nobody types this.
    //
    // Anything else is refused rather than ignored. A typo would otherwise fall through to serving,
    // take the socket its unit owns, and never return; `xtask` would then time out and report a build
    // too old to be asked, sending the reader to reinstall a binary that is already current.
    let args: Vec<String> = env::args().skip(1).collect();
    match args.as_slice() {
        [] => {}
        [only] if only == DOORS_ARG => describe::<T>(),
        _ => fatal::<T>(
            &format!("unknown arguments {args:?}; the only one is `{DOORS_ARG}`"),
            MISCONFIGURED,
        ),
    }

    let bound = listen::<T>().unwrap_or_else(|e| fatal::<T>(&e, MISCONFIGURED));
    eprintln!(
        "{} {} listening on {}",
        T::NAME,
        T::VERSION,
        bound
            .iter()
            .map(|b| fd_name(b.door))
            .collect::<Vec<_>>()
            .join(", ")
    );

    // The first accept loop to end, for any reason, ends the daemon. One door that stops accepting while
    // the others carry on is the failure this project keeps naming: systemd reports the unit active, a
    // `ping` on another door answers, and nothing says the socket has gone quiet. Waiting for every
    // thread instead would report a dead door only once the last one died, which may be never.
    //
    // `Ended` reports from `Drop`, so a panicking loop counts the same as one that returned. That case is
    // real: the per-connection `thread::spawn` below fails when the process is out of threads.
    let (ended, door_ended) = mpsc::channel();
    for b in bound {
        let tell = Ended(fd_name(b.door), ended.clone());
        thread::spawn(move || {
            let _tell = tell;
            accept_forever::<T>(b)
        });
    }
    drop(ended);

    let door = door_ended.recv().unwrap_or(MAIN_FD);
    fatal::<T>(&format!("the {door} door stopped accepting"), 1)
}

/// Accept connections on one door until the listener stops being usable. Returning ends the daemon.
fn accept_forever<T: Mcp>(bound: Bound) {
    // Waiting keeps a repeated failure from spinning at full speed, and giving up after a minute of
    // them turns a door that can no longer accept into an exit systemd can report. A minute, because
    // what reaches here usually clears on its own: running out of descriptors is the common one, and it
    // clears as open connections close. Exiting sooner restarts the daemon into the same condition
    // until the start limit leaves it down for good, which is worse than waiting.
    const PAUSE: Duration = Duration::from_millis(100);
    const GIVE_UP: u32 = 600;

    let mut failures = 0;
    loop {
        match bound.listener.accept() {
            // One thread per connection. The thread gives the connection its identity, its
            // concurrency, and its isolation.
            Ok((conn, _)) => {
                failures = 0;
                let door = bound.door;
                thread::spawn(move || session::<T>(conn, door));
            }
            Err(e) => {
                failures += 1;
                eprintln!("{}: accept: {e} ({failures} in a row)", T::NAME);
                if failures == GIVE_UP {
                    return;
                }
                thread::sleep(PAUSE);
            }
        }
    }
}

/// The name a door is passed under, and the name its `.socket` unit must pin with
/// `FileDescriptorName=`.
fn fd_name(door: &Door) -> &'static str {
    door.suffix.unwrap_or(MAIN_FD)
}

/// Reads the backend's doors and checks them before anything binds. A backend that declares no
/// door, or the same door twice, is a mistake we catch here. A duplicate would otherwise show up as
/// a second bind finding "another daemon" that is really this one.
fn declared<T: Mcp>() -> Result<&'static [Door], String> {
    let doors = T::doors();
    if doors.is_empty() {
        return Err("no doors are declared, so there is nothing to listen on".to_owned());
    }
    for (i, door) in doors.iter().enumerate() {
        if doors[..i].iter().any(|d| d.suffix == door.suffix) {
            return Err(format!("the `{}` door is declared twice", fd_name(door)));
        }
    }
    Ok(doors)
}

fn listen<T: Mcp>() -> Result<Vec<Bound>, String> {
    let doors = declared::<T>()?;
    // Take the first reading of every list that is asked for, before a client can connect and list.
    // From here on a list that moves is a real change, and the lib announces it without the backend
    // having to remember to.
    subs::watch_lists(doors);
    if let Some(bound) = handed_over(doors)? {
        return Ok(bound);
    }

    let mut bound = Vec::new();
    for door in doors {
        let path = socket_path(door, T::NAME)?;
        // Take the door's lock before looking at the socket, and hold it for the life of the process.
        // Probing alone is not enough: connect, unlink, bind has a window in which two daemons both find
        // nothing listening, both unlink, and the loser is left bound to an inode no client can reach
        // while its log says it is serving. That splits the single state this design keeps whole. The
        // lock closes the window, and the kernel releases it when a process dies, so a crash leaves
        // nothing stale to clean up.
        let lock = hold(&path)?;
        // A leftover socket file from a dead daemon should be cleared. Something answering here now is a
        // daemon that does not take the lock - one built before this file existed - so refuse rather than
        // take a name it is serving, and remove the file only when nothing answers.
        if UnixStream::connect(&path).is_ok() {
            return Err(format!(
                "{} is already being served - another {} is running",
                path.display(),
                T::NAME
            ));
        }
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path)
            .map_err(|e| format!("cannot listen on {}: {e}", path.display()))?;
        bound.push(Bound {
            listener,
            door,
            lock: Some(lock),
        });
    }
    Ok(bound)
}

/// Take the lock that says this process owns a door.
///
/// The file sits beside the socket and stays there once made. It is empty, and removing it on exit would
/// reopen the race it closes, so it is left in the runtime directory, which the machine clears at logout.
/// `try_lock` refuses rather than waits: a daemon that cannot have the door should say so and exit, not
/// block for as long as another daemon lives.
fn hold(sock: &Path) -> Result<File, String> {
    let path = sock.with_extension("lock");
    let file = File::create(&path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(e) => Err(format!(
            "{} is held - another daemon has this door ({e})",
            path.display()
        )),
    }
}

/// The listeners systemd passed, when systemd was the process that started the daemon.
fn handed_over(doors: &'static [Door]) -> Result<Option<Vec<Bound>>, String> {
    let ours = env::var("LISTEN_PID")
        .ok()
        .and_then(|pid| pid.parse::<u32>().ok())
        == Some(process::id());
    if !ours {
        return Ok(None);
    }
    let count = env::var("LISTEN_FDS")
        .ok()
        .and_then(|n| n.parse::<i32>().ok())
        .unwrap_or(0);
    if count <= 0 {
        return Ok(None);
    }

    let names = env::var("LISTEN_FDNAMES").unwrap_or_default();
    let matched = doors_for(&names, doors)?;
    if matched.len() != count as usize {
        return Err(format!(
            "systemd passed {count} sockets but LISTEN_FDNAMES named {}; \
             every .socket unit must set FileDescriptorName= to its door",
            matched.len()
        ));
    }

    Ok(Some(
        matched
            .into_iter()
            .enumerate()
            .map(|(offset, door)| Bound {
                // SAFETY: The descriptors arrive in order from 3, this code has not touched them, and
                // LISTEN_PID has confirmed they are for this process. That is the systemd contract
                // for passed sockets.
                listener: unsafe { UnixListener::from_raw_fd(3 + offset as i32) },
                door,
                // systemd owns this socket and holds it across restarts, so there is nothing to lock
                // against: no second daemon can bind a listener systemd already has.
                lock: None,
            })
            .collect(),
    ))
}

/// Lines up `LISTEN_FDNAMES` with the declared doors, in descriptor order.
///
/// The numeric order of the descriptors is not safe to assume, so the units pin
/// `FileDescriptorName=` and the daemon trusts that. The match must be exact both ways. A name the
/// daemon does not declare, or a door nothing was passed for, is a silent misconfiguration: an
/// unserved door looks like a working one until someone tries to use it. Refusing to start now saves
/// a confusing failure later.
fn doors_for(names: &str, doors: &'static [Door]) -> Result<Vec<&'static Door>, String> {
    let all = || {
        doors
            .iter()
            .map(|d| fd_name(d))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let mut matched = Vec::new();
    for passed in names.split(':').filter(|n| !n.is_empty()) {
        let door = doors.iter().find(|d| fd_name(d) == passed).ok_or_else(|| {
            format!(
                "systemd passed a socket named `{passed}`, which this daemon does not \
                 declare; its doors are {}",
                all()
            )
        })?;
        matched.push(door);
    }

    for door in doors {
        if !matched.iter().any(|m| fd_name(m) == fd_name(door)) {
            return Err(format!(
                "nothing was passed for the `{}` door; its .socket unit is missing or not \
                 enabled. Declared doors are {}, and LISTEN_FDNAMES was {names:?}",
                fd_name(door),
                all()
            ));
        }
    }
    Ok(matched)
}

fn socket_path(door: &Door, name: &str) -> Result<PathBuf, String> {
    Ok(crate::xdg::runtime()?.join(format!("{}.sock", door.stem(name))))
}

fn fatal<T: Mcp>(msg: &str, code: i32) -> ! {
    eprintln!("{}: {msg}", T::NAME);
    process::exit(code)
}

// Peer credentials identify the relay's parent session. Socket permissions still control access.
#[cfg(target_os = "linux")]
fn peer_process(conn: &UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    struct Credentials {
        pid: i32,
        uid: u32,
        gid: u32,
    }
    unsafe extern "C" {
        fn getsockopt(
            fd: i32,
            level: i32,
            option: i32,
            value: *mut std::ffi::c_void,
            len: *mut u32,
        ) -> i32;
    }
    let mut credentials = Credentials {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<Credentials>() as u32;
    // Linux SO_PEERCRED fills this fixed structure. The buffer and length remain valid during the call.
    let result = unsafe {
        getsockopt(
            conn.as_raw_fd(),
            1,
            17,
            (&mut credentials as *mut Credentials).cast(),
            &mut len,
        )
    };
    (result == 0 && len as usize == std::mem::size_of::<Credentials>() && credentials.pid > 0)
        .then_some(credentials.pid as u32)
}

#[cfg(not(target_os = "linux"))]
fn peer_process(_: &UnixStream) -> Option<u32> {
    None
}

/// Runs one connection to its end. A reader loop hands each request to its own thread, and one
/// writer drains every reply in order.
fn session<T: Mcp>(conn: UnixStream, door: &'static Door) {
    // A pipe door never reaches the dispatcher below: its messages belong to the far server.
    if let Some(pipe) = &door.pipe {
        return piped::<T>(conn, door, pipe);
    }

    let id = subs::next_id();
    let Ok(write_half) = conn.try_clone() else {
        return;
    };
    let (tx, rx) = mpsc::channel::<Vec<u8>>();

    // One writer owns the socket. Each reply is one write_all, so two answers that finish at once
    // cannot interleave. Only this thread writes, so no lock is held across an I/O call.
    thread::spawn(move || {
        let mut out = write_half;
        for line in rx {
            if out.write_all(&line).is_err() {
                break;
            }
        }
    });

    subs::register(id, tx.clone(), door);
    subs::set_process_id(id, peer_process(&conn));

    let mut heartbeat_tx = None;
    let mut opened = false;
    let inflight = Arc::new(AtomicUsize::new(0));
    let mut lines = Lines::on(conn);
    let session = Session {
        door,
        id,
        tx: tx.clone(),
    };

    while let Some(text) = lines.next(T::NAME) {
        let req: Value = match serde_json::from_slice(text) {
            Ok(req) => req,
            Err(e) => {
                let f = feature::fault(Value::Null, PARSE_ERROR, &format!("invalid JSON: {e}"));
                let _ = tx.send(line(f));
                continue;
            }
        };

        // Responses belong to server requests. They must never enter the request dispatcher.
        if req.get("method").is_none() && req.get("id").is_some() {
            if req.get("result").is_some()
                && let Some(sender) = &heartbeat_tx
            {
                let _ = mpsc::Sender::send(sender, req["id"].clone());
            }
            continue;
        }
        if !opened
            && let Some(presence) = &door.presence
            && let Some(info) = rpc::client_info(&req, &session)
        {
            let peer = crate::Peer { conn: id };
            let result = std::panic::catch_unwind(|| (presence.opened)(peer, &info))
                .unwrap_or_else(|_| Err("connection callback panicked".to_owned()));
            if let Err(why) = result {
                let _ = tx.send(line(feature::fault(req["id"].clone(), -32603, &why)));
                break;
            }
            opened = true;
            match lines.stream() {
                Ok(socket) => {
                    heartbeat_tx = Some(heartbeat(
                        socket,
                        tx.clone(),
                        presence.interval,
                        presence.timeout,
                    ))
                }
                Err(_) => break,
            }
        }

        // A notification has no id and gets no reply. It still reaches the dispatcher, because one
        // notification ends a subscription. It runs on the reader thread, not its own: the one
        // handler edits the registry, so it is cheap and takes no in-flight slot.
        if req.get("id").is_none() {
            rpc::answer::<T>(&req, &session);
            continue;
        }

        // fetch_add returns the count from before this request. If MAX_INFLIGHT are already running,
        // undo the increment and answer BUSY, so a refused request never leaves the counter raised.
        if inflight.fetch_add(1, Ordering::Relaxed) >= MAX_INFLIGHT {
            inflight.fetch_sub(1, Ordering::Relaxed);
            let rid = req.get("id").cloned().unwrap_or(Value::Null);
            let _ = tx.send(line(feature::fault(
                rid,
                BUSY,
                "too many requests in flight",
            )));
            continue;
        }

        let session = session.clone();
        let slot = Slot(Arc::clone(&inflight));
        thread::spawn(move || {
            let _slot = slot;
            if let Some(reply) = rpc::answer::<T>(&req, &session) {
                let _ = session.tx.send(line(reply));
            }
        });
    }

    // Order matters here. Forget the subscriptions first, then drop every sender this thread holds -
    // `tx` and the one inside `session`. The writer lives until the last sender is gone, so an in-flight
    // request's cloned sender keeps it alive until that reply is written, even after the peer has left.
    subs::forget(id);
    drop(heartbeat_tx);
    if opened
        && let Some(presence) = &door.presence
        && std::panic::catch_unwind(|| (presence.closed)(crate::Peer { conn: id })).is_err()
    {
        eprintln!("{}: connection close callback panicked", T::NAME);
    }
    drop(session);
    drop(tx);
}

/// Newline-delimited lines off one connection, read the way every loop in this file reads them.
///
/// Both connection loops - a door that serves features and a door that pipes - want the same two
/// things, and this is the one place they get them: a byte budget, so a runaway line cannot grow
/// into an out-of-memory, and a buffer kept between lines, so an ordinary message allocates
/// nothing after the first. A line near the budget would otherwise leave that capacity on an idle
/// connection for as long as it lives, so anything past `KEEP` is released instead of kept.
struct Lines {
    reader: BufReader<UnixStream>,
    buf: Vec<u8>,
}

impl Lines {
    fn on(conn: UnixStream) -> Lines {
        Lines {
            reader: BufReader::new(conn),
            buf: Vec::new(),
        }
    }

    /// Another handle to the same connection, for a loop that needs one beside the reader.
    fn stream(&mut self) -> std::io::Result<UnixStream> {
        self.reader.get_ref().try_clone()
    }

    /// The next line, without its newline and surrounding space.
    ///
    /// `None` means end of input, or a fault that must close the connection: a message over the
    /// budget, one that ended mid-message, a read error. The journal lines for those belong here,
    /// where the two loops would otherwise say the same thing twice. End of input means the peer
    /// will send nothing more; it does not mean the peer has gone, and the caller keeps answering
    /// what it owes.
    fn next(&mut self, name: &str) -> Option<&[u8]> {
        // The buffer is filled until it holds one whole, non-empty line. The borrow the caller
        // gets is taken once, after the loop, because a borrow tied to the return cannot live
        // across the assignments that recycle the buffer.
        loop {
            match self.buf.capacity() > KEEP {
                true => self.buf = Vec::new(),
                false => self.buf.clear(),
            }
            let read = match self
                .reader
                .by_ref()
                .take(MAX_LINE)
                .read_until(b'\n', &mut self.buf)
            {
                Ok(0) => return None,
                Ok(n) => n,
                Err(_) => return None,
            };
            if !self.buf.ends_with(b"\n") {
                match read as u64 >= MAX_LINE {
                    true => eprintln!("{name}: a message exceeded {MAX_LINE} bytes; closing"),
                    false => eprintln!(
                        "{name}: the input ended in the middle of a message ({read} bytes, no \
                         newline); closing"
                    ),
                }
                return None;
            }
            if !self.buf.trim_ascii().is_empty() {
                break;
            }
        }
        Some(self.buf.trim_ascii())
    }
}

/// Runs one connection to a door that pipes, to its end.
///
/// Nothing here dispatches. Each line is parsed only to tell a request from a notification, so
/// the one that cannot leave can still be answered, and to keep the in-flight count honest. The
/// bytes travel unchanged, so the far server's protocol era and its features are exactly what
/// the client meets. Replies come back through the far end and this connection's writer, in
/// whatever order the far server produces them, and the client matches them by id.
fn piped<T: Mcp>(conn: UnixStream, door: &'static Door, pipe: &Pipe) {
    let id = subs::next_id();
    let Ok(write_half) = conn.try_clone() else {
        return;
    };
    let (tx, rx) = mpsc::channel::<Vec<u8>>();

    // One writer owns the socket, exactly as on a door that serves features: a POST body's reply
    // and a server-push message can finish at once, and only this keeps them from interleaving.
    thread::spawn(move || {
        let mut out = write_half;
        for line in rx {
            if out.write_all(&line).is_err() {
                break;
            }
        }
    });

    subs::register(id, tx.clone(), door);
    subs::set_process_id(id, peer_process(&conn));

    // The far end is built before the first line is read. A server that cannot be reached is
    // known now, and every message on this connection is answered with the same reason below,
    // rather than each line discovering it afresh.
    let far: Option<Arc<dyn PipeEnd>> = match (pipe.connect)(door.suffix, crate::Peer { conn: id })
    {
        Ok(far) => Some(Arc::from(far)),
        Err(why) => {
            eprintln!(
                "{}: the {} door cannot open its far end: {why}",
                T::NAME,
                fd_name(door)
            );
            None
        }
    };

    let inflight = Arc::new(AtomicUsize::new(0));
    let mut lines = Lines::on(conn);
    while let Some(text) = lines.next(T::NAME) {
        let message: Value = match serde_json::from_slice(text) {
            Ok(message) => message,
            Err(e) => {
                let f = feature::fault(Value::Null, PARSE_ERROR, &format!("invalid JSON: {e}"));
                let _ = tx.send(line(f));
                continue;
            }
        };

        // Every message travels on its own thread, a notification no less than a request, so a
        // slow call on the far server cannot hold up the ping behind it. The cap and the BUSY
        // answer are the same rule as on a door that serves features.
        if inflight.fetch_add(1, Ordering::Relaxed) >= MAX_INFLIGHT {
            inflight.fetch_sub(1, Ordering::Relaxed);
            match message.get("id").is_some() && message.get("method").is_some() {
                true => {
                    let rid = message.get("id").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(line(feature::fault(
                        rid,
                        BUSY,
                        "too many requests in flight",
                    )));
                }
                false => eprintln!("{}: a message arrived with too many in flight", T::NAME),
            }
            continue;
        }

        let far = far.clone();
        let slot = Slot(Arc::clone(&inflight));
        let tx = tx.clone();
        let bytes = text.to_vec();
        thread::spawn(move || {
            let _slot = slot;
            let failed = match &far {
                Some(far) => far.send(&message, &bytes).err(),
                None => Some("the far end would not open; see the journal".to_owned()),
            };
            // A forward that cannot leave owes a request its answer, or it waits for one that
            // never comes. A notification or a response is owed nothing, and the journal gets it.
            if let Some(why) = failed {
                match message.get("id").is_some() && message.get("method").is_some() {
                    true => {
                        let rid = message.get("id").cloned().unwrap_or(Value::Null);
                        let _ = tx.send(line(feature::fault(rid, FAREND, &why)));
                    }
                    false => eprintln!("{}: a message could not be forwarded: {why}", T::NAME),
                }
            }
        });
    }

    // The far end closes before the registry entry goes, so a push stream still writing is told
    // to stop rather than failing into a closed channel. Messages already travelling are allowed
    // to finish: each holds its own clone of `tx`, so the writer outlives this thread until they
    // do, and a one-shot pipe that closed its write half still receives what it is owed.
    if let Some(far) = &far {
        far.close();
    }
    subs::forget(id);
    drop(tx);
}

/// Stop a connection only when its client fails to answer a ping. Chat activity is irrelevant.
fn heartbeat(
    socket: UnixStream,
    tx: mpsc::Sender<Vec<u8>>,
    interval: Duration,
    timeout: Duration,
) -> mpsc::Sender<Value> {
    let (reply, replies) = mpsc::channel();
    thread::spawn(move || {
        let mut sequence = 0u64;
        loop {
            let next = std::time::Instant::now() + interval;
            loop {
                match replies
                    .recv_timeout(next.saturating_duration_since(std::time::Instant::now()))
                {
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                    Ok(_) => {}
                }
            }
            sequence += 1;
            let id = serde_json::json!(format!("mcp-heartbeat-{sequence}"));
            if tx
                .send(line(
                    serde_json::json!({"jsonrpc":"2.0", "id":id, "method":"ping"}),
                ))
                .is_err()
            {
                return;
            }
            let deadline = std::time::Instant::now() + timeout;
            loop {
                match replies
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                {
                    Ok(received) if received == id => break,
                    Ok(_) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let _ = socket.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                }
            }
        }
    });
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tool;

    #[test]
    fn heartbeats_keep_quiet_clients_and_close_unresponsive_clients() {
        let (server, mut client) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (tx, sent) = mpsc::channel();
        let replies = heartbeat(
            server,
            tx,
            Duration::from_millis(10),
            Duration::from_millis(100),
        );
        for _ in 0..3 {
            let bytes = sent.recv_timeout(Duration::from_secs(2)).unwrap();
            let ping: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(ping["method"], "ping");
            replies.send(ping["id"].clone()).unwrap();
        }
        let bytes = sent.recv_timeout(Duration::from_secs(2)).unwrap();
        let ping: Value = serde_json::from_slice(&bytes).unwrap();
        // A different response does not satisfy the outstanding heartbeat.
        replies.send(serde_json::json!("wrong-id")).unwrap();
        let mut byte = [0];
        assert_eq!(
            client.read(&mut byte).unwrap(),
            0,
            "missing reply to {}",
            ping["id"]
        );
    }

    const NONE: &[Tool] = &[];
    const DOORS: &[Door] = &[
        Door::new(None, NONE),
        Door::new(Some("readonly"), NONE),
        Door::new(Some("admin"), NONE),
    ];

    /// Names in, door names out, so a failure reads without `Door` needing `Debug`.
    fn matched(names: &str) -> Result<Vec<&'static str>, String> {
        doors_for(names, DOORS).map(|m| m.into_iter().map(fd_name).collect())
    }

    #[test]
    fn a_door_is_found_by_the_name_its_unit_pins_whatever_order_they_arrive_in() {
        // The returned order is descriptor order, not declaration order. That maps each name to fd
        // 3, 4, 5.
        assert_eq!(
            matched("admin:main:readonly").expect("all three declared"),
            ["admin", "main", "readonly"]
        );
    }

    #[test]
    fn a_door_nothing_was_passed_for_refuses_rather_than_going_unserved() {
        let err = matched("main:admin").expect_err("readonly is missing");
        assert!(err.contains("readonly"), "{err}");
    }

    #[test]
    fn a_name_the_daemon_does_not_declare_refuses_rather_than_being_ignored() {
        let err = matched("main:readonly:admin:extra").expect_err("no `extra` door");
        assert!(err.contains("extra"), "{err}");
    }

    #[test]
    fn unnamed_descriptors_cannot_be_guessed_at() {
        let err = matched("").expect_err("no names at all");
        assert!(err.contains("main"), "{err}");
    }

    /// `xtask` writes this into the unit as `Description=`, so a door that says nothing still gets a
    /// line naming it, and one that says something keeps its own words.
    #[test]
    fn a_door_describes_itself_or_is_described_by_which_door_it_is() {
        assert_eq!(DOORS[0].describes("hello"), "hello MCP - the main door");
        assert_eq!(DOORS[2].describes("hello"), "hello MCP - the admin door");

        const SPOKEN: &[Door] =
            &[Door::new(Some("admin"), NONE).described("where a person sets it")];
        assert_eq!(SPOKEN[0].describes("hello"), "where a person sets it");
    }

    /// One door is one line, and the fields are tab separated, so neither may appear in the text.
    #[test]
    fn a_description_never_carries_a_tab_or_a_newline_into_the_unit() {
        const ODD: &[Door] = &[Door::new(None, NONE).described("first\tsecond\nthird")];
        assert_eq!(ODD[0].describes("hello"), "first second third");
    }

    #[test]
    fn a_bare_door_has_no_suffix_and_a_named_one_is_dash_joined() {
        assert_eq!(DOORS[0].stem("liebefechten"), "mcp-liebefechten");
        assert_eq!(DOORS[1].stem("liebefechten"), "mcp-liebefechten-readonly");
    }
}
