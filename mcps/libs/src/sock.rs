//! Two sockets per backend — `mcp-<name>.sock` for everyday traffic, `mcp-<name>-admin.sock` for the
//! admin surface — and one session per connection on either.
//!
//! The socket is the authority on admin-ness. It is decided by which door your connection came through,
//! recorded nowhere on the wire and never re-confirmed, so there is no extra handshake layered over MCP
//! and nothing for a caller to claim or spoof. Because permissions attach to the socket file, the two
//! surfaces can be locked differently.
//!
//! Normally systemd's `.socket` units hold the listeners and pass them to us at startup, which is what
//! lets the daemon sleep idle and be woken by the first connection. We also support binding the paths
//! ourselves (the by-hand path), and both have to keep working or `mcp_shim`'s error hints will lie.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::io::FromRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::{env, fs, process, thread};

use serde_json::Value;

use crate::rpc::{self, Session};
use crate::{Mcp, subs};

/// 64 in-flight calls is plenty. The only realistic route to the cap is long-lived requests that were
/// abandoned, and no human paces fast enough to hit it. Overflow answers a plain `BUSY` instead of
/// spawning unbounded threads — refusing openly beats silently ballooning into thousands.
const MAX_INFLIGHT: usize = 64;

/// Ceiling on a single request. A neighbour in our own uid is trusted, but a page running a runaway
/// loop is an ordinary accident, and an uncapped `read_line` is exactly how that becomes an OOM.
/// `take` hands `read_until` this byte budget.
const MAX_LINE: u64 = 1 << 20;

/// What the admin socket's unit declares in `FileDescriptorName=`; we match on it to tell the doors
/// apart.
const ADMIN_FD: &str = "admin";

const PARSE_ERROR: i32 = -32700;
const BUSY: i32 = -32000;

/// One of the two listeners, remembering which door it belongs to.
struct Door {
    listener: UnixListener,
    admin: bool,
}

pub(crate) fn serve<T: Mcp>() -> ! {
    let doors = listen::<T>().unwrap_or_else(|e| fatal::<T>(&e));
    eprintln!(
        "{} {} listening ({} door{})",
        T::NAME,
        T::VERSION,
        doors.len(),
        if doors.len() == 1 { "" } else { "s" }
    );

    let mut accepting: Vec<_> = doors
        .into_iter()
        .map(|door| thread::spawn(move || accept_forever::<T>(door)))
        .collect();

    // An accept loop returns on its own only when its listener is broken, and then no traffic can be
    // served anymore: quit and let systemd report the failure rather than staying up with a dead door.
    while let Some(handle) = accepting.pop() {
        let _ = handle.join();
    }
    fatal::<T>("every listener stopped")
}

fn accept_forever<T: Mcp>(door: Door) {
    loop {
        match door.listener.accept() {
            // Connection and session are the same thing: one thread per connection hands the session
            // its identity, its concurrency, and its isolation for free.
            Ok((conn, _)) => {
                let admin = door.admin;
                thread::spawn(move || session::<T>(conn, admin));
            }
            Err(e) => eprintln!("{}: accept: {e}", T::NAME),
        }
    }
}

fn listen<T: Mcp>() -> Result<Vec<Door>, String> {
    if let Some(doors) = handed_over()? {
        return Ok(doors);
    }

    let mut doors = Vec::new();
    for (suffix, admin) in [("", false), ("-admin", true)] {
        let path = socket_path::<T>(suffix)?;
        // A leftover socket file (dead daemon) should be cleared — but never by grabbing a name a live
        // daemon holds: two writers would quietly tear apart the single state this whole design exists
        // to keep. So connect and refuse first, and only clear what is provably stale.
        if UnixStream::connect(&path).is_ok() {
            return Err(format!(
                "{} is already being served — another {} is running",
                path.display(),
                T::NAME
            ));
        }
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path)
            .map_err(|e| format!("cannot listen on {}: {e}", path.display()))?;
        doors.push(Door { listener, admin });
    }
    Ok(doors)
}

/// The listeners systemd handed us, if it was the one that started us.
///
/// Descriptors come from fd 3 upward and `LISTEN_FDNAMES` names them: their numeric order is not a
/// guarantee, so the units pin `FileDescriptorName=` and that is what we trust. Two or more unnamed
/// descriptors is configuration to refuse outright — an admin socket left serving the plain tool set
/// is a silently-wrong state, and those are worse than not running.
fn handed_over() -> Result<Option<Vec<Door>>, String> {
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
    let mut names = names.split(':').filter(|n| !n.is_empty());
    let mut doors = Vec::new();
    for offset in 0..count {
        let name = names.next();
        if count > 1 && name.is_none() {
            return Err(format!(
                "systemd passed {count} sockets but no LISTEN_FDNAMES to tell them apart; \
                 the .socket units must each set FileDescriptorName= (one of them `{ADMIN_FD}`)"
            ));
        }
        // SAFETY: the descriptors arrive consecutive from 3, untouched by us, and LISTEN_PID has
        // already confirmed they are for this process — the systemd contract for passed sockets.
        let listener = unsafe { UnixListener::from_raw_fd(3 + offset) };
        doors.push(Door {
            listener,
            admin: name == Some(ADMIN_FD),
        });
    }
    Ok(Some(doors))
}

fn socket_path<T: Mcp>(suffix: &str) -> Result<PathBuf, String> {
    env::var_os("XDG_RUNTIME_DIR")
        .map(|dir| PathBuf::from(dir).join(format!("mcp-{}{suffix}.sock", T::NAME)))
        .ok_or_else(|| {
            "XDG_RUNTIME_DIR is not set, so there is no per-user runtime directory to listen in"
                .to_owned()
        })
}

fn fatal<T: Mcp>(msg: &str) -> ! {
    eprintln!("{}: {msg}", T::NAME);
    process::exit(1)
}

// Who can connect is settled before we ever see a peer: `$XDG_RUNTIME_DIR` is ours and `0700`, so the
// kernel has already turned away every other user, and no Unix socket is reachable over the network.
//
// A `SO_PEERCRED` check would only re-prove that, so it is deliberately absent. `UnixStream::peer_cred`
// is still unstable (rust-lang/rust#42839), and adopting `libc` — the one dependency that would exist
// in the whole Rust tree — to re-derive a guarantee we already hold is a poor trade. If it stabilises,
// it is a three-line change and worth revisiting.

/// Run one connection to completion: a reader loop hands each request to its own thread, and every
/// reply is queued through a single writer.
fn session<T: Mcp>(conn: UnixStream, admin: bool) {
    let id = subs::next_id();
    let Ok(write_half) = conn.try_clone() else {
        return;
    };
    let (tx, rx) = mpsc::channel::<Vec<u8>>();

    // A dedicated writer owns the socket. Each reply is one `write_all`, so simultaneous answers
    // cannot interleave mid-line — and because only this thread ever writes, no lock spans an I/O call.
    thread::spawn(move || {
        let mut out = write_half;
        for line in rx {
            if out.write_all(&line).is_err() {
                break;
            }
        }
    });

    subs::register(id, tx.clone());

    let inflight = Arc::new(AtomicUsize::new(0));
    let mut reader = BufReader::new(conn);

    loop {
        let mut buf = Vec::new();
        // `take` gives `read_until` a byte budget, so the buffer cannot grow without bound as bytes
        // keep arriving.
        match reader.by_ref().take(MAX_LINE).read_until(b'\n', &mut buf) {
            Ok(0) => break, // EOF is just the reader's half closing: finish what we owe, then close
            Ok(_) if !buf.ends_with(b"\n") => {
                eprintln!("{}: a message exceeded {MAX_LINE} bytes; closing", T::NAME);
                break;
            }
            Ok(_) => {}
            Err(_) => break,
        }

        let text = String::from_utf8_lossy(&buf);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(text) {
            Ok(req) => req,
            Err(e) => {
                let f = rpc::fault(Value::Null, PARSE_ERROR, &format!("invalid JSON: {e}"));
                let _ = tx.send(line(f));
                continue;
            }
        };

        // A notification has no id, is not answered, and does not need a thread.
        if req.get("id").is_none() {
            continue;
        }

        if inflight.fetch_add(1, Ordering::Relaxed) >= MAX_INFLIGHT {
            inflight.fetch_sub(1, Ordering::Relaxed);
            let rid = req.get("id").cloned().unwrap_or(Value::Null);
            let _ = tx.send(line(rpc::fault(rid, BUSY, "too many requests in flight")));
            continue;
        }

        let tx = tx.clone();
        let inflight = Arc::clone(&inflight);
        thread::spawn(move || {
            if let Some(reply) = rpc::answer::<T>(&req, &Session { admin, id }) {
                let _ = tx.send(line(reply));
            }
            inflight.fetch_sub(1, Ordering::Relaxed);
        });
    }

    // Teardown order matters: forget the subscription first, drop our own sender second. The writer
    // persists until the very last sender is gone, so an in-flight request's sender clone keeps it
    // alive until that reply is written — even after the peer has left.
    subs::forget(id);
    drop(tx);
}

fn line(v: Value) -> Vec<u8> {
    let mut bytes = v.to_string().into_bytes();
    bytes.push(b'\n');
    bytes
}
