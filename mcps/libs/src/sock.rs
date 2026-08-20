//! One socket per declared [`Door`], and one session per connection on any of them.
//!
//! The socket is the authority on what a connection may do. It is decided by which door your
//! connection came through, recorded nowhere on the wire and never re-confirmed, so there is no extra
//! handshake layered over MCP and nothing for a caller to claim or spoof. Because permissions attach
//! to the socket file, the doors can be locked differently from one another.
//!
//! Normally systemd's `.socket` units hold the listeners and pass them to us at startup, which is what
//! lets the daemon sleep idle and be woken by the first connection. We also support binding the paths
//! ourselves (the by-hand path), and both have to keep working or `mcpcat`'s error hints will lie.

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
use crate::{Door, Mcp, subs};

/// 64 in-flight calls is plenty. No human paces fast enough to hit it, and a subscription does not
/// count against it: `subscriptions/listen` registers and returns, so the entry that keeps a page
/// watching outlives the request thread. Overflow answers a plain `BUSY` instead of spawning unbounded
/// threads - refusing openly beats silently ballooning into thousands.
const MAX_INFLIGHT: usize = 64;

/// Ceiling on a single request. A neighbour in our own uid is trusted, but a page running a runaway
/// loop is an ordinary accident, and an uncapped `read_line` is exactly how that becomes an OOM.
/// `take` hands `read_until` this byte budget.
const MAX_LINE: u64 = 1 << 20;

/// What a bare door calls itself in `FileDescriptorName=`. Its socket has no suffix, but systemd still
/// needs a name to pass it under.
const MAIN_FD: &str = "main";

/// Exit code for "this daemon is misconfigured". The service units set `RestartPreventExitStatus=2`,
/// because a restart cannot cure a door whose unit is missing - it would only loop.
const MISCONFIGURED: i32 = 2;

const PARSE_ERROR: i32 = -32700;
const BUSY: i32 = -32000;

/// A listener, and the door it belongs to.
struct Bound {
    listener: UnixListener,
    door: &'static Door,
}

pub(crate) fn serve<T: Mcp>() -> ! {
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

    let mut accepting: Vec<_> = bound
        .into_iter()
        .map(|b| thread::spawn(move || accept_forever::<T>(b)))
        .collect();

    // An accept loop returns on its own only when its listener is broken, and then no traffic can be
    // served anymore: quit and let systemd report the failure rather than staying up with a dead door.
    while let Some(handle) = accepting.pop() {
        let _ = handle.join();
    }
    fatal::<T>("every listener stopped", 1)
}

fn accept_forever<T: Mcp>(bound: Bound) {
    loop {
        match bound.listener.accept() {
            // Connection and session are the same thing: one thread per connection hands the session
            // its identity, its concurrency, and its isolation for free.
            Ok((conn, _)) => {
                let door = bound.door;
                thread::spawn(move || session::<T>(conn, door));
            }
            Err(e) => eprintln!("{}: accept: {e}", T::NAME),
        }
    }
}

/// The name a door is passed under, and the one its `.socket` unit must pin with
/// `FileDescriptorName=`.
fn fd_name(door: &Door) -> &'static str {
    door.suffix.unwrap_or(MAIN_FD)
}

/// The backend's doors, checked before anything is bound. A backend that declares nothing, or the same
/// door twice, is a bug we can catch here - and a duplicate would otherwise surface as the second bind
/// finding "another daemon" that is really us.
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
    if let Some(bound) = handed_over(doors)? {
        return Ok(bound);
    }

    let mut bound = Vec::new();
    for door in doors {
        let path = socket_path(door, T::NAME)?;
        // A leftover socket file (dead daemon) should be cleared - but never by grabbing a name a live
        // daemon holds: two writers would quietly tear apart the single state this whole design exists
        // to keep. So connect and refuse first, and only clear what is provably stale.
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
        bound.push(Bound { listener, door });
    }
    Ok(bound)
}

/// The listeners systemd handed us, if it was the one that started us.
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
                // SAFETY: the descriptors arrive consecutive from 3, untouched by us, and LISTEN_PID
                // has already confirmed they are for this process - the systemd contract for passed
                // sockets.
                listener: unsafe { UnixListener::from_raw_fd(3 + offset as i32) },
                door,
            })
            .collect(),
    ))
}

/// Line up `LISTEN_FDNAMES` with the declared doors, in fd order.
///
/// The numeric order of the descriptors is nobody's to assume, so the units pin `FileDescriptorName=`
/// and that is what we trust. The match must be exact in both directions: a name we do not declare,
/// or a door nothing was passed for, is a configuration that is silently wrong - an unserved door
/// looks identical to a working one until someone tries to use it, which is worse than not running.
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
    env::var_os("XDG_RUNTIME_DIR")
        .map(|dir| PathBuf::from(dir).join(format!("{}.sock", door.stem(name))))
        .ok_or_else(|| {
            "XDG_RUNTIME_DIR is not set, so there is no per-user runtime directory to listen in"
                .to_owned()
        })
}

fn fatal<T: Mcp>(msg: &str, code: i32) -> ! {
    eprintln!("{}: {msg}", T::NAME);
    process::exit(code)
}

// Who can connect is settled before we ever see a peer: `$XDG_RUNTIME_DIR` is ours and `0700`, so the
// kernel has already turned away every other user, and no Unix socket is reachable over the network.
//
// A `SO_PEERCRED` check would only re-prove that, so it is deliberately absent. `UnixStream::peer_cred`
// is still unstable (rust-lang/rust#42839), and adopting `libc` - the one dependency that would exist
// in the whole Rust tree - to re-derive a guarantee we already hold is a poor trade. If it stabilises,
// it is a three-line change and worth revisiting.

/// Run one connection to completion: a reader loop hands each request to its own thread, and every
/// reply is queued through a single writer.
fn session<T: Mcp>(conn: UnixStream, door: &'static Door) {
    let id = subs::next_id();
    let Ok(write_half) = conn.try_clone() else {
        return;
    };
    let (tx, rx) = mpsc::channel::<Vec<u8>>();

    // A dedicated writer owns the socket. Each reply is one `write_all`, so simultaneous answers
    // cannot interleave mid-line - and because only this thread ever writes, no lock spans an I/O call.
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
            // No newline, so either the message is longer than we will read or the peer stopped in
            // the middle of one. The two need different answers from whoever reads the journal, and
            // saying "too long" about a short line sends them looking in the wrong place.
            Ok(n) if !buf.ends_with(b"\n") => {
                match n as u64 >= MAX_LINE {
                    true => eprintln!("{}: a message exceeded {MAX_LINE} bytes; closing", T::NAME),
                    false => eprintln!(
                        "{}: the input ended in the middle of a message ({n} bytes, no newline); \
                         closing",
                        T::NAME
                    ),
                }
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

        // A notification has no id and is not answered. It still reaches the dispatcher, because one
        // of them ends a subscription. It runs on this thread rather than its own: the only handler
        // edits the registry, so it is cheap by construction, and it takes no in-flight slot.
        if req.get("id").is_none() {
            rpc::answer::<T>(
                &req,
                &Session {
                    door,
                    id,
                    tx: tx.clone(),
                },
            );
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
            let session = Session {
                door,
                id,
                tx: tx.clone(),
            };
            if let Some(reply) = rpc::answer::<T>(&req, &session) {
                let _ = tx.send(line(reply));
            }
            inflight.fetch_sub(1, Ordering::Relaxed);
        });
    }

    // Teardown order matters: forget the subscription first, drop our own sender second. The writer
    // persists until the very last sender is gone, so an in-flight request's sender clone keeps it
    // alive until that reply is written - even after the peer has left.
    subs::forget(id);
    drop(tx);
}

fn line(v: Value) -> Vec<u8> {
    let mut bytes = v.to_string().into_bytes();
    bytes.push(b'\n');
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tool;

    const NONE: &[Tool] = &[];
    const DOORS: &[Door] = &[
        Door::new(None, NONE),
        Door::new(Some("readonly"), NONE),
        Door::new(Some("admin"), NONE),
    ];

    /// Names in, door names out - so a failure is readable without `Door` having to be `Debug`.
    fn matched(names: &str) -> Result<Vec<&'static str>, String> {
        doors_for(names, DOORS).map(|m| m.into_iter().map(fd_name).collect())
    }

    #[test]
    fn a_door_is_found_by_the_name_its_unit_pins_whatever_order_they_arrive_in() {
        // The order returned is fd order, not declaration order - that is what maps name to fd 3, 4, 5.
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

    #[test]
    fn a_bare_door_has_no_suffix_and_a_named_one_is_dash_joined() {
        assert_eq!(DOORS[0].stem("liebefechten"), "mcp-liebefechten");
        assert_eq!(DOORS[1].stem("liebefechten"), "mcp-liebefechten-readonly");
    }
}
