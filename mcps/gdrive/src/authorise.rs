//! The few minutes during which a person is saying yes to Google.
//!
//! Google hands the answer back by redirecting the browser to an address of our choosing, so something
//! here has to be listening at that address. That is all this is: one socket on the loopback interface,
//! open for as long as it takes somebody to click, and shut again afterwards.
//!
//! A daemon that reads files has no business running a web server, and this was left out of the first
//! version for that reason: the person fetched a token elsewhere and pasted it in. That turned out to
//! be the whole of the difficulty. Getting a token by hand means a console, an OAuth playground, three
//! scope choices and a copied secret, and it has to be done again every week, because Google expires
//! these tokens after seven days and will not re-issue one silently. Sixty lines of listener replaces
//! all of it with one button and one yes.
//!
//! It listens on the loopback interface only, on a port the kernel chooses, for one request, for five
//! minutes. Nothing outside this machine can reach it, and it is not running at any other time.

use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::{config, oauth};

/// How long to keep the socket open waiting for somebody to finish clicking.
const PATIENCE: Duration = Duration::from_secs(300);

/// Whether an authorisation is already waiting, so two cannot run at once.
///
/// Two would each hold a port and each expect the code, and Google would send it to whichever port
/// was in the URL the person actually opened. One at a time removes the question.
static WAITING: Mutex<bool> = Mutex::new(false);

/// Start listening, and answer with where to send the person.
///
/// Returns as soon as the socket is open, because the person has to be given the address before they
/// can go to it. The token arrives on a thread of its own, minutes later, and lands in the keyring by
/// itself; the status card is what says it worked.
pub fn begin() -> Result<String, String> {
    let setup = config::setup()?;
    if setup.client_id.is_empty() {
        return Err(
            "set the OAuth client first: its id and secret come from one client of type \
                    Desktop app in the Google Cloud console."
                .to_owned(),
        );
    }
    let secret = config::client_secret()?;

    {
        let mut waiting = mcp::lock(&WAITING, "the authorisation in progress");
        if *waiting {
            return Err(
                "an authorisation is already open. Finish the one in your browser, or wait \
                        five minutes for it to lapse."
                    .to_owned(),
            );
        }
        *waiting = true;
    }

    // Port zero: the kernel picks a free one. A fixed port would fight with whatever else wants it,
    // and a Desktop OAuth client accepts any loopback port without registering one, which is the
    // whole reason this flow can work without a redirect URI to configure.
    let listener = match TcpListener::bind("127.0.0.1:0").and_then(|l| {
        l.set_nonblocking(true)?;
        Ok(l)
    }) {
        Ok(listener) => listener,
        Err(e) => {
            *mcp::lock(&WAITING, "the authorisation in progress") = false;
            return Err(format!("cannot open a port to catch Google's answer: {e}"));
        }
    };
    let port = match listener.local_addr() {
        Ok(address) => address.port(),
        Err(e) => {
            *mcp::lock(&WAITING, "the authorisation in progress") = false;
            return Err(format!("cannot read the port we just opened: {e}"));
        }
    };

    let url = oauth::consent_url(&setup.client_id, port);
    let client_id = setup.client_id.clone();
    std::thread::spawn(move || {
        wait_for_google(&listener, &client_id, &secret, port);
        *mcp::lock(&WAITING, "the authorisation in progress") = false;
    });
    Ok(url)
}

/// Whether a person is part way through authorising right now.
pub fn in_progress() -> bool {
    *mcp::lock(&WAITING, "the authorisation in progress")
}

/// Accept the one request Google's redirect makes, and turn it into a stored token.
fn wait_for_google(listener: &TcpListener, client_id: &str, secret: &str, port: u16) {
    let deadline = Instant::now() + PATIENCE;
    while Instant::now() < deadline {
        let Ok((mut stream, _)) = listener.accept() else {
            // Nothing yet. Nonblocking accept says so by failing, which is not an error here.
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let asked = BufReader::new(&stream)
            .lines()
            .next()
            .and_then(Result::ok)
            .unwrap_or_default();
        let answer = read_answer(&asked);
        let worked = match answer {
            Ok(code) => finish(client_id, secret, &code, port),
            Err(why) => {
                eprintln!("gdrive: the person did not authorise: {why}");
                false
            }
        };
        oauth::landing(&mut stream, worked);
        mcp::changed(mcp::STATUS);
        return;
    }
    eprintln!("gdrive: nobody finished authorising within {PATIENCE:?}; the port is closed again");
}

/// The `code` Google put in the redirect, or why there is none.
fn read_answer(request_line: &str) -> Result<String, String> {
    let target = request_line.split_whitespace().nth(1).unwrap_or("");
    let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
    let mut code = None;
    let mut refused = None;
    for pair in query.split('&') {
        match pair.split_once('=') {
            Some(("code", value)) => code = Some(unescape(value)),
            Some(("error", value)) => refused = Some(unescape(value)),
            _ => {}
        }
    }
    match (code, refused) {
        (Some(code), _) if !code.is_empty() => Ok(code),
        (_, Some(why)) => Err(why),
        _ => Err("Google's redirect carried neither a code nor a reason".to_owned()),
    }
}

/// Redeem the code and store what comes back. True when the person is authorised afterwards.
fn finish(client_id: &str, secret: &str, code: &str, port: u16) -> bool {
    match oauth::redeem(client_id, secret, code, port)
        .and_then(|token| config::set_refresh_token(&token))
    {
        Ok(()) => true,
        Err(e) => {
            // Nobody is waiting on this thread, so the journal is where it can be said. The status
            // card stays as it was, which is what tells a person it did not work.
            eprintln!("gdrive: could not finish authorising: {e}");
            false
        }
    }
}

/// Percent-decoding, for the two values that arrive in a redirect.
fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'%' if at + 2 < bytes.len() => {
                let pair = std::str::from_utf8(&bytes[at + 1..at + 3]).unwrap_or("");
                match u8::from_str_radix(pair, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        at += 3;
                    }
                    Err(_) => {
                        out.push(bytes[at]);
                        at += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                at += 1;
            }
            byte => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The code is read out of the request line Google's redirect makes, which is the only thing this
    /// listener ever has to parse.
    #[test]
    fn the_code_is_read_out_of_the_redirect() {
        let line = "GET /?code=4%2F0AX4abc-def&scope=https%3A%2F%2Fwww.googleapis.com HTTP/1.1";
        assert_eq!(read_answer(line).expect("a code"), "4/0AX4abc-def");
    }

    /// A person who presses Cancel is not an error to swallow: Google says why, and that is what the
    /// journal should carry.
    #[test]
    fn a_refusal_comes_back_as_the_reason_google_gave() {
        let line = "GET /?error=access_denied HTTP/1.1";
        assert_eq!(read_answer(line).expect_err("a refusal"), "access_denied");
    }

    /// Anything else is neither, and saying so beats storing an empty token.
    #[test]
    fn a_redirect_with_neither_is_refused() {
        assert!(read_answer("GET / HTTP/1.1").is_err());
        assert!(read_answer("GET /?code= HTTP/1.1").is_err());
    }

    #[test]
    fn percent_escapes_and_plus_signs_are_undone() {
        assert_eq!(unescape("a%2Fb+c%20d"), "a/b c d");
        // A stray percent is left alone rather than eating the bytes after it.
        assert_eq!(unescape("100%"), "100%");
    }
}
