//! A plain-HTTP provider on 127.0.0.1, answering from canned rules in the REST shapes.
//!
//! The fake is dumb on purpose: it matches a request against the rules the test wrote, newest
//! first, and answers the canned body, so every provider shape lives in the test that asserts it,
//! and the fake cannot develop opinions of its own. It records every request, can hold an answer
//! for a while, and can truly refuse connections by dropping its listener for a spell.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Rule {
    method: String,
    path_has: String,
    status: u16,
    body: String,
    hold: Duration,
}

/// One request the daemon made, as the fake read it.
#[derive(Clone, Debug)]
pub struct Seen {
    pub method: String,
    pub path: String,
    pub body: String,
}

#[derive(Default)]
struct State {
    rules: Vec<Rule>,
    seen: Vec<Seen>,
    /// When set, the accept loop drops its listener, sleeps this long, and rebinds, so the port
    /// truly refuses connections for the spell.
    refuse: Option<Duration>,
}

pub struct Fake {
    /// The base URL a provider entry points at.
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl Fake {
    pub fn start() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the fake");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let state: Arc<Mutex<State>> = Arc::default();
        let for_loop = state.clone();
        std::thread::spawn(move || {
            let mut listening = Some(listener);
            loop {
                let refuse = for_loop.lock().expect("fake state").refuse.take();
                if let Some(spell) = refuse {
                    drop(listening.take());
                    std::thread::sleep(spell);
                    // The port may hold TIME_WAIT leftovers for a moment; keep trying.
                    listening = loop {
                        match TcpListener::bind(addr) {
                            Ok(again) => {
                                again.set_nonblocking(true).expect("nonblocking");
                                break Some(again);
                            }
                            Err(_) => std::thread::sleep(Duration::from_millis(50)),
                        }
                    };
                }
                let Some(listener) = &listening else { continue };
                match listener.accept() {
                    Ok((sock, _)) => {
                        let per_conn = for_loop.clone();
                        std::thread::spawn(move || serve(sock, per_conn));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Fake {
            url: format!("http://127.0.0.1:{}/v1", addr.port()),
            state,
        }
    }

    /// Answer `status` with `body` for requests whose path contains `path_has`. A rule added
    /// later wins over an earlier one, so a test reshapes the world by adding rules.
    pub fn on(&self, method: &str, path_has: &str, status: u16, body: &mcp::Value) {
        self.on_slow(method, path_has, status, body, Duration::ZERO);
    }

    /// The same, holding the answer for `hold` first.
    pub fn on_slow(
        &self,
        method: &str,
        path_has: &str,
        status: u16,
        body: &mcp::Value,
        hold: Duration,
    ) {
        let text = match body {
            mcp::Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        self.state.lock().expect("fake state").rules.insert(
            0,
            Rule {
                method: method.to_owned(),
                path_has: path_has.to_owned(),
                status,
                body: text,
                hold,
            },
        );
    }

    /// The requests whose path contains `path_has`, in order.
    pub fn requests(&self, path_has: &str) -> Vec<Seen> {
        self.state
            .lock()
            .expect("fake state")
            .seen
            .iter()
            .filter(|seen| seen.path.contains(path_has))
            .cloned()
            .collect()
    }

    pub fn count(&self, path_has: &str) -> usize {
        self.requests(path_has).len()
    }

    /// Truly refuse connections for `spell`: the listener is dropped and rebound afterwards.
    pub fn refuse_for(&self, spell: Duration) {
        self.state.lock().expect("fake state").refuse = Some(spell);
        // Give the accept loop a beat to act, so the next connection already meets a closed port.
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Read one HTTP/1.1 request, record it, and answer it from the rules.
fn serve(sock: TcpStream, state: Arc<Mutex<State>>) {
    let mut reader = BufReader::new(sock);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
        return;
    }
    let mut request = line.split_whitespace();
    let method = request.next().unwrap_or("").to_owned();
    let path = request.next().unwrap_or("").to_owned();

    let mut length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; length];
    if length > 0 && reader.read_exact(&mut body).is_err() {
        return;
    }
    let body = String::from_utf8_lossy(&body).into_owned();

    let (status, answer, hold) = {
        let mut state = state.lock().expect("fake state");
        state.seen.push(Seen {
            method: method.clone(),
            path: path.clone(),
            body,
        });
        match state
            .rules
            .iter()
            .find(|rule| rule.method == method && path.contains(&rule.path_has))
        {
            Some(rule) => (rule.status, rule.body.clone(), rule.hold),
            None => (
                404,
                format!(
                    "{{\"error\":{{\"message\":\"the fake has no rule for {method} {path}\"}}}}"
                ),
                Duration::ZERO,
            ),
        }
    };
    if !hold.is_zero() {
        std::thread::sleep(hold);
    }
    let reason = if status == 200 { "OK" } else { "Nope" };
    let reply = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
        answer.len()
    );
    let mut sock = reader.into_inner();
    let _ = sock.write_all(reply.as_bytes());
    let _ = sock.flush();
}
