//! The sockets, and one session on one of them.
//!
//! A backend listens on **two** paths: `mcp-<name>.sock` for everyday use and `mcp-<name>-admin.sock`
//! for the admin surface. Which door a connection arrived at is what decides the tools it may see — a
//! property of the socket rather than a claim in a message, so nothing has to be trusted and there is no
//! handshake of our own on top of MCP. It also means the two can be given different permissions.
//!
//! systemd's `.socket` units normally own the listening sockets and hand them over as file descriptors,
//! so the daemon starts on the first connection and may exit when idle without anything being lost.
//! Binding the paths ourselves is the by-hand path, and both must keep working or `mcp_shim`'s error
//! hints lie.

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

/// Generous on purpose. The only realistic way to reach it is abandoned long work holding slots, and at
/// a human's interaction rate that cannot starve anything. Refusing honestly beats forking ten thousand
/// threads.
const MAX_INFLIGHT: usize = 64;

/// One request may not be larger than this. A local peer in our own uid is not a threat, but a runaway
/// loop in a page is a plausible accident, and an unbounded `read_line` is how that becomes an OOM.
const MAX_LINE: u64 = 1 << 20;

/// What the admin socket's `.socket` unit calls itself in `FileDescriptorName=`.
const ADMIN_FD: &str = "admin";

const PARSE_ERROR: i32 = -32700;
const BUSY: i32 = -32000;

/// One way in.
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

    // An accept loop only ends if its listener is unrecoverable, and then there is nothing left to
    // serve: better to die and let systemd say so than to sit here with one door shut.
    while let Some(handle) = accepting.pop() {
        let _ = handle.join();
    }
    fatal::<T>("every listener stopped")
}

fn accept_forever<T: Mcp>(door: Door) {
    loop {
        match door.listener.accept() {
            // One thread per connection, one connection per session: a session's identity, lifetime and
            // isolation are all just this socket.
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
        // A stale socket file left by a killed daemon must go, but stealing the name from a *live* one
        // would silently split the state this whole design exists to keep single. So ask first.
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

/// The sockets systemd is already listening on, if it started us.
///
/// Passed descriptors begin at 3, and `LISTEN_FDNAMES` says which is which: the order they arrive in is
/// not ours to assume, so the units set `FileDescriptorName=` and we read it. More than one descriptor
/// without names is a misconfiguration worth refusing — an admin socket silently serving the everyday
/// tool set is exactly the kind of quietly-wrong state that is worse than being down.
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
        // SAFETY: systemd passes its listening sockets as consecutive descriptors from 3, and this
        // process has not touched them. `ours` has already checked LISTEN_PID names us.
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

// Who may connect is settled before we see them: `$XDG_RUNTIME_DIR` is `0700` and ours, so the kernel
// has already refused every other user, and nothing on the network can reach a Unix socket at all.
//
// A `SO_PEERCRED` check on top of that would be belt and braces, and it is deliberately absent:
// `UnixStream::peer_cred` is still unstable (rust-lang/rust#42839), and pulling in `libc` — which would
// be the only dependency in the whole Rust tree — to re-derive a guarantee we already hold would be a
// poor trade. Revisit if it stabilises; it costs three lines then.

/// One session: read lines, answer each in its own thread, write through one sender.
fn session<T: Mcp>(conn: UnixStream, admin: bool) {
    let id = subs::next_id();
    let Ok(write_half) = conn.try_clone() else {
        return;
    };
    let (tx, rx) = mpsc::channel::<Vec<u8>>();

    // The sole writer. One `write_all` per message, so two answers finishing at once cannot interleave,
    // and no lock is held across a write.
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
        // `take` bounds the allocation: `read_until` alone would grow for as long as bytes arrive.
        match reader.by_ref().take(MAX_LINE).read_until(b'\n', &mut buf) {
            Ok(0) => break, // the peer is done; a half-close means "finish what you owe, then close"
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

    // Forget the subscriptions first, then drop our own sender: the writer thread ends once the last
    // sender is gone, and a request still in flight legitimately keeps it alive until it answers.
    subs::forget(id);
    drop(tx);
}

fn line(v: Value) -> Vec<u8> {
    let mut bytes = v.to_string().into_bytes();
    bytes.push(b'\n');
    bytes
}
