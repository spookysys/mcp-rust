//! Enough HTTP/1.1 for the backends here, and no more.
//!
//! CalDAV is HTTP with four extra methods and an XML body, and a model provider's API is JSON over
//! POST, so this is a request writer and a response reader over a [`Stream`]. It does what those
//! requests need: auth (Basic, or a header the caller adds), `Content-Length` and chunked
//! bodies, and a connection kept open between requests to one host. It does not do cookies, caching,
//! compression, HTTP/2, or redirects. A redirect comes back as a status and a `Location` header for the
//! caller to act on, because the one place CalDAV follows one is discovery, and there it must decide.
//!
//! Bodies are text. Every body here is XML, iCalendar, or JSON, all UTF-8, so a body is decoded once here
//! and every reader above gets a `&str`. A byte that is not valid UTF-8 becomes the replacement
//! character rather than failing the request, because a mangled description should not lose you the
//! rest of the calendar.

use std::io::{BufRead, BufReader, Read, Write};

use std::time::Duration;

use crate::b64;
use crate::tls::{Stream, TIMEOUT};

/// An address split into the parts a request needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    /// Path and query together, starting with `/`. This is the request target, written as it arrives.
    pub path: String,
}

impl Url {
    /// Read an absolute URL. Anything but `http` and `https` is refused, because those are the two this
    /// can open and a `file:` or `gopher:` URL here is a mistake worth naming.
    pub fn parse(text: &str) -> Result<Url, String> {
        let text = text.trim();
        let (scheme, rest) = text
            .split_once("://")
            .ok_or_else(|| format!("`{text}` is not an absolute URL"))?;
        let scheme = scheme.to_ascii_lowercase();
        let default_port = match scheme.as_str() {
            "https" => 443,
            "http" => 80,
            _ => {
                return Err(format!(
                    "`{scheme}` is not a scheme this can open; use http or https"
                ));
            }
        };

        let (authority, path) = match rest.find('/') {
            Some(at) => (&rest[..at], &rest[at..]),
            None => (rest, "/"),
        };
        // Credentials in the URL are a 1990s idea that still parses. Drop them: the password belongs in
        // the keyring, and silently using one written here would be a second, invisible place to set it.
        let authority = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);

        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty() => (
                host,
                port.parse()
                    .map_err(|_| format!("`{port}` is not a port"))?,
            ),
            _ => (authority, default_port),
        };
        if host.is_empty() {
            return Err(format!("`{text}` names no host"));
        }

        Ok(Url {
            scheme,
            host: host.to_ascii_lowercase(),
            port,
            path: if path.is_empty() {
                "/".to_owned()
            } else {
                path.to_owned()
            },
        })
    }

    /// Resolve `href` the way a browser would: absolute, protocol-relative, rooted, or relative to this
    /// URL's directory. A DAV response is full of hrefs in all four shapes.
    pub fn join(&self, href: &str) -> Result<Url, String> {
        let href = href.trim();
        if href.contains("://") {
            return Url::parse(href);
        }
        if let Some(rest) = href.strip_prefix("//") {
            return Url::parse(&format!("{}://{rest}", self.scheme));
        }
        let path = if let Some(rooted) = href.strip_prefix('/') {
            format!("/{rooted}")
        } else {
            let directory = self.path.rsplit_once('/').map_or("/", |(before, _)| before);
            format!("{directory}/{href}")
        };
        Ok(Url {
            path,
            ..self.clone()
        })
    }

    /// Scheme, host, and port: what two URLs must share to be the same server.
    pub fn origin(&self) -> String {
        format!("{}://{}:{}", self.scheme, self.host, self.port)
    }

    /// The URL written out again, which is what a tool reports so a later call can pass it back.
    pub fn text(&self) -> String {
        let default = matches!(
            (self.scheme.as_str(), self.port),
            ("https", 443) | ("http", 80)
        );
        if default {
            format!("{}://{}{}", self.scheme, self.host, self.path)
        } else {
            format!("{}://{}:{}{}", self.scheme, self.host, self.port, self.path)
        }
    }
}

/// What the server said.
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    /// Header names lowercased, so a lookup never has to guess the server's capitalisation.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Response {
    /// The first value of a header, by lowercase name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// True for 2xx.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Why a request failed, and whether any of it had left this machine.
///
/// `sent` is false only when the failure came before the first byte of the request was written:
/// resolving, connecting, or the TLS handshake. From the first write on it is true, even when the
/// error makes it likely nothing arrived, because a caller that pays per request must not send one
/// twice on a guess. `Display` is the message alone, so an error shown to a person reads as before.
#[derive(Debug)]
pub struct Failure {
    pub sent: bool,
    pub message: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// For a caller whose errors are strings, `?` keeps working.
impl From<Failure> for String {
    fn from(failure: Failure) -> String {
        failure.message
    }
}

/// A connection to one host, reused across requests.
///
/// CalDAV asks several questions in a row - discovery is three round trips before the first calendar -
/// and a TLS handshake for each would be most of the time spent. So the connection is kept and reused
/// while the server allows it. If the server closes it, or a read fails part way, the next request
/// dials again: a stale connection is a normal event on a keep-alive, never an error to report.
pub struct Client {
    host: String,
    port: u16,
    tls: bool,
    /// `Basic <base64>`, built once, or `None` from [`Client::bare`]. Every CalDAV request carries
    /// it, because those servers answer 401 to an unauthenticated request and a challenge round trip
    /// per request would double the traffic. A provider API wants a header of its own instead, and
    /// the caller passes that through `headers`.
    auth: Option<String>,
    /// The read and write deadline for the sockets this client opens.
    read: Duration,
    open: Option<Stream>,
}

impl Client {
    /// A client for the server `url` names, authenticating as `user`.
    pub fn new(url: &Url, user: &str, password: &str) -> Client {
        Client {
            host: url.host.clone(),
            port: url.port,
            tls: url.scheme == "https",
            auth: Some(format!(
                "Basic {}",
                b64::encode(format!("{user}:{password}").as_bytes())
            )),
            read: TIMEOUT,
            open: None,
        }
    }

    /// A client that writes no `Authorization` line, for a server whose key travels in a header of
    /// its own, or in none, as a local model server wants.
    pub fn bare(url: &Url) -> Client {
        Client {
            host: url.host.clone(),
            port: url.port,
            tls: url.scheme == "https",
            auth: None,
            read: TIMEOUT,
            open: None,
        }
    }

    /// The same client, with `read` as the deadline for the sockets it opens from now on. The
    /// default is [`TIMEOUT`]; a model thinking about an hour of audio answers later than that.
    pub fn patient(mut self, read: Duration) -> Client {
        self.read = read;
        self
    }

    /// The same credentials, for the server `url` names. For a server the configured one pointed at:
    /// a redirect, or a calendar home kept on another host.
    pub fn at(&self, url: &Url) -> Client {
        Client {
            host: url.host.clone(),
            port: url.port,
            tls: url.scheme == "https",
            auth: self.auth.clone(),
            read: self.read,
            open: None,
        }
    }

    /// True when `url` is the server this client was built for. A caller checks it before sending, so a
    /// URL that arrived in a tool argument cannot redirect the password to a host of its author's
    /// choosing.
    pub fn serves(&self, url: &Url) -> bool {
        url.host == self.host && url.port == self.port && (url.scheme == "https") == self.tls
    }

    /// Send one request and read the whole answer.
    ///
    /// A kept connection that turns out to be dead is retried once on a fresh one. That is not a
    /// general retry: it happens only when the failure is the first write or read on a socket that was
    /// already open, which is exactly the shape of a server that closed an idle connection.
    pub fn request(
        &mut self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<Response, Failure> {
        if !self.serves(url) {
            return Err(Failure {
                sent: false,
                message: format!(
                    "refusing to send to {}: this client is for {}://{}:{}",
                    url.origin(),
                    if self.tls { "https" } else { "http" },
                    self.host,
                    self.port
                ),
            });
        }

        let reused = self.open.is_some();
        match self.exchange(method, url, headers, body) {
            Ok(response) => Ok(response),
            Err(e) if reused => {
                self.open = None;
                self.exchange(method, url, headers, body)
                    .map_err(|again| Failure {
                        sent: again.sent,
                        message: format!(
                            "{} (a kept connection had also failed: {})",
                            again.message, e.message
                        ),
                    })
            }
            Err(e) => {
                self.open = None;
                Err(e)
            }
        }
    }

    fn exchange(
        &mut self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<Response, Failure> {
        let early = |message: String| Failure {
            sent: false,
            message,
        };
        let mut stream = match self.open.take() {
            Some(stream) => stream,
            None if self.tls => {
                Stream::connect_tls_for(&self.host, self.port, self.read).map_err(early)?
            }
            None => Stream::connect_for(&self.host, self.port, self.read).map_err(early)?,
        };

        let mut request = format!("{method} {} HTTP/1.1\r\n", url.path);
        // The default port is left off Host:, which is what every other client does and what a server
        // matching virtual hosts expects to see.
        let default = matches!((self.tls, self.port), (true, 443) | (false, 80));
        if default {
            request.push_str(&format!("Host: {}\r\n", self.host));
        } else {
            request.push_str(&format!("Host: {}:{}\r\n", self.host, self.port));
        }
        if let Some(auth) = &self.auth {
            request.push_str(&format!("Authorization: {auth}\r\n"));
        }
        request.push_str("User-Agent: mcp-rust\r\n");
        request.push_str("Accept: */*\r\n");
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        // Always a length, even zero. A request with a method the server does not know and no length is
        // where servers start guessing, and a guess here would desynchronise the connection.
        request.push_str(&format!(
            "Content-Length: {}\r\n\r\n",
            body.map_or(0, str::len)
        ));

        stream
            .write_all(request.as_bytes())
            .and_then(|()| stream.write_all(body.unwrap_or("").as_bytes()))
            .and_then(|()| stream.flush())
            .map_err(|e| Failure {
                sent: true,
                message: format!("cannot send {method} to {}: {e}", url.text()),
            })?;

        let mut reader = BufReader::new(stream);
        let response = read_response(&mut reader).map_err(|e| Failure {
            sent: true,
            message: format!("cannot read the answer to {method} {}: {e}", url.text()),
        })?;

        // Keep the connection only if both sides still want it. HTTP/1.1 keeps by default, so the test
        // is for the header that opts out.
        let closing = response
            .header("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));
        if !closing {
            self.open = Some(reader.into_inner());
        }
        Ok(response)
    }
}

/// Read a status line, the headers, and the body, leaving the reader on the next response.
fn read_response(reader: &mut BufReader<Stream>) -> Result<Response, String> {
    let status_line = read_line(reader)?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| format!("`{status_line}` is not an HTTP status line"))?;

    let mut headers = Vec::new();
    loop {
        let line = read_line(reader)?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }

    let find = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let chunked =
        find("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let length: Option<usize> = find("content-length").and_then(|v| v.trim().parse().ok());

    let body = if chunked {
        read_chunked(reader)?
    } else if let Some(length) = length {
        let mut bytes = vec![0; length];
        reader
            .read_exact(&mut bytes)
            .map_err(|e| format!("the body stopped after fewer than {length} bytes: {e}"))?;
        bytes
    } else if status == 204 || status == 304 || (100..200).contains(&status) {
        // These statuses carry no body by definition, so there is nothing to wait for.
        Vec::new()
    } else {
        // No length and no chunking means the body ends when the connection does. Reading to the end is
        // then correct, and the connection is spent either way.
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .map_err(|e| format!("the body stopped early: {e}"))?;
        bytes
    };

    Ok(Response {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

/// One CRLF-terminated line, with the line ending removed.
fn read_line(reader: &mut BufReader<Stream>) -> Result<String, String> {
    let mut line = Vec::new();
    let read = reader
        .read_until(b'\n', &mut line)
        .map_err(|e| e.to_string())?;
    if read == 0 {
        return Err("the server closed the connection without answering".to_owned());
    }
    while line.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
        line.pop();
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

/// Read a chunked body: each chunk is a hexadecimal length, the bytes, and a CRLF, ending at length 0.
fn read_chunked(reader: &mut BufReader<Stream>) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    loop {
        let header = read_line(reader)?;
        // A chunk length may carry extensions after a semicolon. Nothing here uses them.
        let size = header.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size, 16)
            .map_err(|_| format!("`{header}` is not a chunk length"))?;
        if size == 0 {
            // The trailer: header lines until a blank one, which nothing here reads.
            while !read_line(reader)?.is_empty() {}
            return Ok(body);
        }
        let mut chunk = vec![0; size];
        reader
            .read_exact(&mut chunk)
            .map_err(|e| format!("a chunk of {size} bytes stopped early: {e}"))?;
        body.extend_from_slice(&chunk);
        // The CRLF that closes the chunk.
        read_line(reader)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_splits_into_the_parts_a_request_needs() {
        let url = Url::parse("https://dav.example.org/calendars/me/?x=1").expect("a url");
        assert_eq!(url.scheme, "https");
        assert_eq!(url.host, "dav.example.org");
        assert_eq!(url.port, 443);
        assert_eq!(url.path, "/calendars/me/?x=1");
    }

    #[test]
    fn a_missing_path_becomes_the_root_and_a_port_is_read() {
        let url = Url::parse("http://dav.example.org:8008").expect("a url");
        assert_eq!((url.port, url.path.as_str()), (8008, "/"));
    }

    /// A password written into the URL is dropped rather than used, so there is one place a password
    /// can be set and it is the keyring.
    #[test]
    fn credentials_in_a_url_are_dropped() {
        let url = Url::parse("https://someone:hunter2@dav.example.org/").expect("a url");
        assert_eq!(url.host, "dav.example.org");
        assert_eq!(url.text(), "https://dav.example.org/");
    }

    #[test]
    fn a_scheme_this_cannot_open_is_refused_by_name() {
        assert!(
            Url::parse("file:///etc/passwd")
                .unwrap_err()
                .contains("file")
        );
    }

    #[test]
    fn an_href_resolves_in_all_four_shapes() {
        let base = Url::parse("https://dav.example.org/dav/me/calendar/").expect("a base");
        assert_eq!(base.join("/p/other/").expect("rooted").path, "/p/other/");
        assert_eq!(
            base.join("event.ics").expect("relative").path,
            "/dav/me/calendar/event.ics"
        );
        assert_eq!(
            base.join("https://other.example/x").expect("absolute").host,
            "other.example"
        );
        let protocol_relative = base.join("//other.example/x").expect("protocol relative");
        assert_eq!(
            (
                protocol_relative.scheme.as_str(),
                protocol_relative.host.as_str()
            ),
            ("https", "other.example")
        );
    }

    /// The check that keeps a calendar URL out of a tool argument from re-addressing the request.
    #[test]
    fn a_client_serves_only_the_host_it_was_built_for() {
        let base = Url::parse("https://dav.example.org/dav/").expect("a base");
        let client = Client::new(&base, "me", "hunter2");
        assert!(client.serves(&Url::parse("https://dav.example.org/other/").expect("same host")));
        assert!(!client.serves(&Url::parse("https://elsewhere.example/dav/").expect("other host")));
        assert!(!client.serves(&Url::parse("http://dav.example.org/dav/").expect("other scheme")));
    }

    /// The request a bare client writes: no `Authorization`, the caller's own header instead, and
    /// the workspace's user agent. Checked on the wire against a real listener, because a header is
    /// bytes, not a field to inspect.
    #[test]
    fn a_bare_client_sends_no_authorization_line() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let served = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = std::io::Read::read(&mut sock, &mut buf).expect("read");
                got.extend_from_slice(&buf[..n]);
            }
            std::io::Write::write_all(
                &mut sock,
                b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
            )
            .expect("answer");
            String::from_utf8_lossy(&got).into_owned()
        });

        let url = Url::parse(&format!("http://127.0.0.1:{port}/x")).expect("a url");
        let mut client = Client::bare(&url);
        let response = client
            .request("GET", &url, &[("X-Key", "k")], None)
            .expect("a response");
        assert_eq!(response.status, 204);
        let request = served.join().expect("the request");
        assert!(!request.contains("Authorization:"), "{request}");
        assert!(request.contains("User-Agent: mcp-rust\r\n"), "{request}");
        assert!(request.contains("X-Key: k\r\n"), "{request}");
    }

    /// A failure before the first byte says so, which is what allows a retry on a request that
    /// costs money.
    #[test]
    fn a_failure_before_the_first_byte_says_it_was_not_sent() {
        let url = Url::parse("http://127.0.0.1:1/x").expect("a url");
        let failure = Client::bare(&url)
            .request("GET", &url, &[], None)
            .expect_err("port 1 answers nobody");
        assert!(!failure.sent, "{failure}");
    }

    #[test]
    fn the_default_port_is_left_out_of_the_written_url() {
        assert_eq!(
            Url::parse("https://dav.example.org:443/x")
                .expect("a url")
                .text(),
            "https://dav.example.org/x"
        );
        assert_eq!(
            Url::parse("https://dav.example.org:8443/x")
                .expect("a url")
                .text(),
            "https://dav.example.org:8443/x"
        );
    }
}
