//! `mcp-remote`: connect an agent that speaks only stdio to an MCP server on another machine.
//!
//! This is a port of the npm package of the same name, with the same command line, so a registration
//! moves over by changing only the program. An agent starts one process per connection, as it starts
//! the npm package, and the process ends when the agent closes its input.
//!
//! It is the one program in this repository that is not a daemon, and the reason is the setup. A
//! daemon is reached through `ncat -U <socket>`, which carries nothing but the socket, so each server
//! would need its own settings, its own socket unit, and a copy of its key in the keyring. Here the
//! agent's registration says everything, and `${NAME}` in a header comes from the agent's
//! environment. The npm package costs tens of megabytes per process because of Node; this one costs a
//! few, so one process per connection is affordable.
//!
//! What processes for one server share is the OAuth token and the client registration, in the
//! keyring. See `oauth.rs` for how they take turns on it.

mod oauth;
mod remote;
mod target;

use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};

use mcp::{Value, json};

use crate::remote::Remote;

/// The code for a message that could not reach the far server. It is in the JSON-RPC range for server
/// errors, because the far server's trouble is not the agent's mistake.
const FAR_END: i32 = -32001;
const PARSE_ERROR: i32 = -32700;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{}", target::USAGE);
        return;
    }
    let target = match target::parse(&args, |name| std::env::var(name).ok()) {
        Ok(target) => target,
        Err(e) => {
            eprintln!("mcp-remote: {e}\n\n{}", target::USAGE);
            std::process::exit(2);
        }
    };

    let out = Out::start();
    let remote = Remote::new(target, out.clone());
    let flight = Arc::new(Flight::default());

    let mut input = std::io::stdin().lock();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match input.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = buf.trim_ascii();
        if line.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_slice(line) {
            Ok(message) => message,
            Err(e) => {
                out.deliver(&fault(
                    Value::Null,
                    PARSE_ERROR,
                    &format!("invalid JSON: {e}"),
                ));
                continue;
            }
        };
        // Each message travels on its own thread, so a slow call on the far server cannot hold up
        // the ping behind it. Replies come back in whatever order the far server sends them, and the
        // agent matches them by id.
        let bytes = line.to_vec();
        let remote = Arc::clone(&remote);
        let out = out.clone();
        let ticket = Flight::board(&flight);
        std::thread::spawn(move || {
            let _ticket = ticket;
            if let Err(why) = remote.send(&message, &bytes) {
                // A request is owed an answer, or the agent waits for one that never comes. A
                // notification or a response is owed nothing.
                match (message.get("id"), message.get("method")) {
                    (Some(id), Some(_)) => {
                        out.deliver(&fault(id.clone(), FAR_END, &why));
                    }
                    _ => eprintln!("mcp-remote: a message could not be forwarded: {why}"),
                }
            }
        });
    }

    // The end of the input does not mean the agent has gone: a one-shot client closes its input and
    // then waits for the answers. So the replies still owed are written first.
    flight.land();
    remote.close();
    out.finish();
}

/// A JSON-RPC error answer, as one line.
fn fault(id: Value, code: i32, message: &str) -> Vec<u8> {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
        .to_string()
        .into_bytes()
}

/// Standard output, shared by every thread that has something for the agent.
///
/// One writer thread owns it, so two messages that finish together cannot interleave their bytes.
#[derive(Clone)]
pub struct Out {
    tx: mpsc::Sender<Line>,
    /// Set when a write fails, which means the agent no longer reads.
    gone: Arc<AtomicBool>,
}

enum Line {
    Message(Vec<u8>),
    /// Everything before this is written; answer on the sender.
    Flush(mpsc::Sender<()>),
}

impl Out {
    fn start() -> Out {
        let (tx, rx) = mpsc::channel::<Line>();
        let gone = Arc::new(AtomicBool::new(false));
        let writer_gone = Arc::clone(&gone);
        std::thread::spawn(move || {
            let mut stdout = std::io::stdout().lock();
            for line in rx {
                match line {
                    Line::Message(bytes) => {
                        if stdout
                            .write_all(&bytes)
                            .and_then(|()| stdout.flush())
                            .is_err()
                        {
                            writer_gone.store(true, Ordering::Relaxed);
                        }
                    }
                    Line::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Out { tx, gone }
    }

    /// Write one message to the agent, on a line of its own. `false` means the agent no longer reads.
    pub fn deliver(&self, message: &[u8]) -> bool {
        let mut line = message.to_vec();
        if !line.ends_with(b"\n") {
            line.push(b'\n');
        }
        self.tx.send(Line::Message(line)).is_ok() && self.alive()
    }

    /// Whether the agent still reads what this process writes.
    pub fn alive(&self) -> bool {
        !self.gone.load(Ordering::Relaxed)
    }

    /// Wait until everything delivered so far is written. The process exits next, and a message still
    /// in the channel would be lost with it.
    fn finish(&self) {
        let (done, wait) = mpsc::channel();
        if self.tx.send(Line::Flush(done)).is_ok() {
            let _ = wait.recv();
        }
    }
}

/// The messages still travelling, so the end of input can wait for their answers.
#[derive(Default)]
struct Flight {
    count: Mutex<usize>,
    landed: Condvar,
}

/// One message in flight. Dropping it, also during a panic, takes it off the count.
struct Ticket(Arc<Flight>);

impl Flight {
    /// The count, locked. A poisoned lock stops the process, as everywhere in this repository.
    fn count(&self) -> std::sync::MutexGuard<'_, usize> {
        self.count
            .lock()
            .unwrap_or_else(|_| mcp::poisoned("the messages in flight"))
    }

    fn board(flight: &Arc<Flight>) -> Ticket {
        *flight.count() += 1;
        Ticket(Arc::clone(flight))
    }

    /// Wait until no message is in flight.
    fn land(&self) {
        let mut count = self.count();
        while *count > 0 {
            count = self
                .landed
                .wait(count)
                .unwrap_or_else(|_| mcp::poisoned("the messages in flight"));
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        *self.0.count() -= 1;
        self.0.landed.notify_all();
    }
}
