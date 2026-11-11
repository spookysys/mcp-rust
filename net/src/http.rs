//! Enough HTTP/1.1 to speak CalDAV and a JSON API, and no more.
//!
//! This is a request writer and a response reader over a [`Stream`]. It does what those two callers
//! need: one `Authorization` header of whatever kind, `Content-Length` and chunked bodies, and a
//! connection kept open between requests to one host. It does not do cookies, caching, compression, or
//! HTTP/2.
//!
//! It does not follow a redirect either. A redirect comes back as a status and a `Location` header, and
//! the caller decides, because the two callers decide differently: CalDAV discovery has to know which
//! URL it ended up at, and a file download must drop the account's token before it follows a redirect
//! to a storage host.
//!
//! A body is bytes. Most of them are UTF-8 text - XML, iCalendar, JSON - and [`Response::text`] reads
//! one back as text, replacing any byte that is not. A download and an upload are the cases that are
//! not text at all, and decoding one here would hand the caller a corrupt file.

use std::borrow::Cow;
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

/// Percent-encode one value for a query string or a path segment.
///
/// Everything outside the unreserved set of RFC 3986 is escaped, `/` and `&` and `=` included, so the
/// result is safe wherever a single value goes and never ends that value early. A search term and a
/// spreadsheet range both arrive in a tool argument, and both hold characters that would otherwise be
/// read as structure.
pub fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// What the server said.
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    /// Header names lowercased, so a lookup never has to guess the server's capitalisation.
    pub headers: Vec<(String, String)>,
    /// The body as it arrived. Bytes, because a file download is not text: decoding one to a `String`
    /// would replace every byte that is not UTF-8 and hand back a corrupt file. Call [`Response::text`]
    /// for the answers that are text, which is all of the XML and JSON ones.
    pub body: Vec<u8>,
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

    /// The body read as text, with anything that is not UTF-8 replaced.
    pub fn text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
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
    /// The whole `Authorization` header value, built once and sent on every request, because a server
    /// that answers 401 to an unauthenticated request would otherwise cost a challenge round trip each
    /// time. Empty for a host that wants no credentials.
    auth: String,
    /// The read and write deadline for the sockets this client opens.
    read: Duration,
    open: Option<Stream>,
}

impl Client {
    /// A client for the server `url` names, authenticating as `user`. HTTP Basic, which is what CalDAV
    /// and the mail providers here want.
    pub fn new(url: &Url, user: &str, password: &str) -> Client {
        Client::with_auth(
            url,
            &format!(
                "Basic {}",
                b64::encode(format!("{user}:{password}").as_bytes())
            ),
        )
    }

    /// A client that sends `auth` as its whole `Authorization` header, or none when `auth` is empty.
    ///
    /// `Bearer <token>` is the OAuth case. The empty case is for a host that must be reached without
    /// credentials, such as the storage host a download redirects to: that URL carries its own
    /// permission in the query, and sending the account's token to another host would be handing it to
    /// whoever the first host named.
    pub fn with_auth(url: &Url, auth: &str) -> Client {
        Client {
            host: url.host.clone(),
            port: url.port,
            tls: url.scheme == "https",
            auth: auth.to_owned(),
            read: TIMEOUT,
            open: None,
        }
    }

    /// A client that writes no `Authorization` line, for a server whose key travels in a header of
    /// its own, or in none, as a local model server wants.
    pub fn bare(url: &Url) -> Client {
        Client::with_auth(url, "")
    }

    /// The same client, with `read` as the deadline for the sockets it opens from now on. The
    /// default is [`TIMEOUT`]; a model thinking about an hour of audio answers later than that.
    pub fn patient(mut self, read: Duration) -> Client {
        self.read = read;
        self
    }

    /// Replace the `Authorization` header on a client that is already open.
    ///
    /// An OAuth access token lasts an hour and the client outlives it, so the refreshed token arrives
    /// here rather than in a new client. The kept connection is still the right one: the token changed,
    /// the host did not.
    pub fn set_auth(&mut self, auth: &str) {
        self.auth = auth.to_owned();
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

    /// Send one request whose body is text.
    ///
    /// Everything but a file upload passes text, and this is that call. It is
    /// [`request_bytes`](Self::request_bytes) with the body read as UTF-8.
    pub fn request(
        &mut self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<Response, Failure> {
        self.request_bytes(method, url, headers, body.map(str::as_bytes))
    }

    /// Send one request whose body is bytes, so a file can be uploaded as it is.
    ///
    /// A file upload carries bytes that are not text, and reading them into a `String` on the way out
    /// would replace every byte that is not UTF-8 and send a corrupt file. Everything else passes text
    /// and goes through [`request`](Self::request), which calls this.
    ///
    /// A kept connection that turns out to be dead is retried once on a fresh one. That is not a
    /// general retry: it happens only when the failure is the first write or read on a socket that was
    /// already open, which is exactly the shape of a server that closed an idle connection.
    pub fn request_bytes(
        &mut self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Response, Failure> {
        self.checked(url)?;
        self.retry(|client| client.exchange(method, url, headers, body))
    }

    /// Send one request and hold its answer open while the body arrives.
    ///
    /// This is [`request_bytes`](Self::request_bytes) for an answer that is a stream. A streamable
    /// MCP server answers a POST with one when it has progress to send, and holds a GET open for
    /// messages it wants to push. Both are server-sent events, and the caller reads
    /// [`Streamed::event`] until the body ends.
    ///
    /// The kept connection belongs to the returned [`Streamed`] until the caller either reads the
    /// whole body through [`Streamed::whole`] or drops it, which closes the connection. A caller
    /// that takes the events and stops must drop the stream, or the client has no connection for
    /// its next request.
    pub fn stream(
        &mut self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Streamed, Failure> {
        self.checked(url)?;
        self.retry(|client| client.opening(method, url, headers, body))
    }

    /// Refuse a URL that is not this client's server, before anything is sent.
    fn checked(&self, url: &Url) -> Result<(), Failure> {
        if self.serves(url) {
            return Ok(());
        }
        let mine = format!(
            "{}://{}:{}",
            if self.tls { "https" } else { "http" },
            self.host,
            self.port
        );
        let message = if self.auth.is_empty() {
            format!(
                "this client is for {mine} and cannot reach {}",
                url.origin()
            )
        } else {
            format!(
                "refusing to send credentials to {}: this account is on {mine}",
                url.origin()
            )
        };
        Err(Failure {
            sent: false,
            message,
        })
    }

    /// Run `work`, and once more on a fresh connection when a kept one was already dead.
    ///
    /// A server may close an idle connection at any time, and a failure on the first write or read
    /// is the shape that leaves. A fresh connection answers the same request, so the caller never
    /// sees that failure. Nothing else is retried: a request that may have arrived must not be sent
    /// twice, because the far end may already have acted on it.
    fn retry<T>(&mut self, work: impl Fn(&mut Client) -> Result<T, Failure>) -> Result<T, Failure> {
        let reused = self.open.is_some();
        match work(self) {
            Ok(answer) => Ok(answer),
            Err(e) => {
                self.open = None;
                if !reused {
                    return Err(e);
                }
                work(self).map_err(|again| Failure {
                    sent: again.sent,
                    message: format!(
                        "{} (a kept connection had also failed: {})",
                        again.message, e.message
                    ),
                })
            }
        }
    }

    /// Write one request and read the head of its answer.
    fn send(
        &mut self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<BufReader<Stream>, Failure> {
        // Nothing has left this machine until the first write, so a failure here is one a caller may
        // retry without sending twice.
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
        if !self.auth.is_empty() {
            request.push_str(&format!("Authorization: {}\r\n", self.auth));
        }
        request.push_str("User-Agent: mcp-rust\r\n");
        // A caller's own Accept replaces the default. A second Accept line is not merged by every
        // server: a Streamable HTTP server reads the first one, and answers `*/*` with 406.
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("accept"))
        {
            request.push_str("Accept: */*\r\n");
        }
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        // Always a length, even zero. A request with a method the server does not know and no length is
        // where servers start guessing, and a guess here would desynchronise the connection.
        request.push_str(&format!(
            "Content-Length: {}\r\n\r\n",
            body.map_or(0, <[u8]>::len)
        ));

        stream
            .write_all(request.as_bytes())
            .and_then(|()| stream.write_all(body.unwrap_or(&[])))
            .and_then(|()| stream.flush())
            .map_err(|e| Failure {
                sent: true,
                message: format!("cannot send {method} to {}: {e}", url.text()),
            })?;

        let reader = BufReader::new(stream);
        Ok(reader)
    }

    /// Send one request whose answer is read whole.
    fn exchange(
        &mut self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Response, Failure> {
        let reader = self.send(method, url, headers, body)?;
        let (response, reader) = read_response(reader).map_err(|e| Failure {
            sent: true,
            message: format!("cannot read the answer to {method} {}: {e}", url.text()),
        })?;

        // Keep the connection only if both sides still want it. HTTP/1.1 keeps by default, so the test
        // is for the header that opts out.
        let closing = response
            .header("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));
        if !closing {
            self.adopt(reader.into_inner());
        }
        Ok(response)
    }

    /// Send one request whose answer is held open.
    fn opening(
        &mut self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Streamed, Failure> {
        let reader = self.send(method, url, headers, body)?;
        Streamed::opening(reader).map_err(|e| Failure {
            sent: true,
            message: format!("cannot read the answer to {method} {}: {e}", url.text()),
        })
    }

    /// Take back a connection whose body ended at a clean boundary.
    fn adopt(&mut self, stream: Stream) {
        self.open = Some(stream);
    }
}

/// How one response's body is laid out, read from its headers.
#[derive(PartialEq)]
enum Body {
    /// Chunked: each chunk a hexadecimal length, the last one length zero.
    Chunked,
    /// Exactly this many bytes.
    Length(usize),
    /// None at all: 204, 304, and the 1xx range carry no body by definition.
    Empty,
    /// Everything until the connection closes.
    ToEnd,
}

/// The status, the headers, and how the body is laid out.
type Head = (u16, Vec<(String, String)>, Body);

/// Read a status line and the headers, leaving the reader at the first byte of the body.
fn read_head(reader: &mut BufReader<Stream>) -> Result<Head, String> {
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
        Body::Chunked
    } else if let Some(length) = length {
        Body::Length(length)
    } else if status == 204 || status == 304 || (100..200).contains(&status) {
        Body::Empty
    } else {
        // No length and no chunking means the body ends when the connection does.
        Body::ToEnd
    };
    Ok((status, headers, body))
}

/// One response, held open while its body is still arriving.
///
/// [`Client::stream`] builds one. The body is decoded the same way whichever way it is read, so
/// a chunked body meets one state machine whether a caller takes it all at once or as it comes.
/// The two callers that want it as it comes are the push stream of a streamable MCP server, whose
/// GET answer never ends, and a POST the server answers with a stream rather than a value; both
/// read [`event`](Self::event) until the server ends the body.
pub struct Streamed {
    status: u16,
    headers: Vec<(String, String)>,
    reader: BufReader<Stream>,
    body: Body,
    /// For a chunked body, the bytes left in the current chunk; for one with a length, the bytes
    /// left overall. Zero in a chunked body means the next chunk has not been stepped to.
    left: usize,
    /// A chunk's bytes have begun, so a CRLF closes the chunk before the next chunk header.
    after: bool,
    /// The final chunk of a chunked body has ended, so there is no more to read.
    done: bool,
    /// Body bytes read but not yet used: the tail of a fill that ran past a line ending.
    pending: Vec<u8>,
}

impl Streamed {
    /// Read one response's head and hold its body open.
    fn opening(mut reader: BufReader<Stream>) -> Result<Streamed, String> {
        let (status, headers, body) = read_head(&mut reader)?;
        let left = match body {
            Body::Length(length) => length,
            _ => 0,
        };
        Ok(Streamed {
            status,
            headers,
            reader,
            body,
            left,
            after: false,
            done: false,
            pending: Vec::new(),
        })
    }

    /// The status the server answered with.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// Another handle to the socket under this stream, so another thread can wake a blocked read.
    pub fn handle(&self) -> std::io::Result<std::net::TcpStream> {
        self.reader.get_ref().handle()
    }

    /// Take the read deadline off the connection under this stream.
    ///
    /// A stream that carries events is quiet for as long as the server has nothing to send, and a
    /// deadline would report that quiet as a fault. Call this once the answer has arrived and the
    /// body is known to be a stream, and keep [`handle`](Self::handle) to stop it.
    pub fn quiet(&self) -> Result<(), String> {
        self.reader
            .get_ref()
            .quiet()
            .map_err(|e| format!("cannot take the deadline off the stream: {e}"))
    }

    /// The first value of a header, by lowercase name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// Whether the body is server-sent events, by the type the server named for it.
    pub fn events(&self) -> bool {
        self.header("content-type")
            .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"))
    }

    /// Read more of the body into the pending bytes, or say the body has ended.
    fn fill(&mut self) -> Result<bool, String> {
        if self.done {
            return Ok(false);
        }
        let mut piece = [0u8; PIECE];
        let want = match self.body {
            Body::Empty => return Ok(false),
            Body::ToEnd => piece.len(),
            Body::Length(..) => self.left.min(piece.len()),
            Body::Chunked => {
                if self.left == 0 && !self.next_chunk()? {
                    self.done = true;
                    return Ok(false);
                }
                self.left.min(piece.len())
            }
        };
        if want == 0 {
            return Ok(false);
        }
        let got = self
            .reader
            .by_ref()
            .take(want as u64)
            .read(&mut piece[..want])
            .map_err(|e| e.to_string())?;
        if got == 0 {
            // A connection that closed with bytes still promised. A body that ends with the
            // connection has none promised, and this is its ordinary end.
            return match self.left {
                0 => Ok(false),
                more => Err(format!("the body stopped with {more} bytes still promised")),
            };
        }
        // Only a promised length counts down. A body that ends with the connection promises none, so
        // there is nothing to subtract and the count would underflow on its first byte.
        if !matches!(self.body, Body::ToEnd) {
            self.left -= got;
        }
        self.pending.extend_from_slice(&piece[..got]);
        Ok(true)
    }

    /// Step to the next chunk of a chunked body. `false` when the final chunk has ended.
    fn next_chunk(&mut self) -> Result<bool, String> {
        if self.after {
            // The CRLF that closes the chunk before this header.
            read_line(&mut self.reader)?;
            self.after = false;
        }
        let header = read_line(&mut self.reader)?;
        // A chunk length may carry extensions after a semicolon. Nothing here uses them.
        let size = header.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size, 16)
            .map_err(|_| format!("`{header}` is not a chunk length"))?;
        if size == 0 {
            // The trailer: header lines until a blank one, which nothing here reads.
            while !read_line(&mut self.reader)?.is_empty() {}
            return Ok(false);
        }
        self.left = size;
        self.after = true;
        Ok(true)
    }

    /// One line of the body, with its line ending removed. `None` at the end of the body.
    fn line(&mut self) -> Result<Option<String>, String> {
        loop {
            if let Some(at) = self.pending.iter().position(|&b| b == b'\n') {
                let mut line: Vec<u8> = self.pending.drain(..=at).collect();
                while line.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                    line.pop();
                }
                return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
            }
            if !self.fill()? {
                // A last line with no ending: return it rather than lose it, and let the caller
                // decide what it is worth.
                let rest = String::from_utf8_lossy(&self.pending).into_owned();
                self.pending.clear();
                return match rest.is_empty() {
                    true => Ok(None),
                    false => Ok(Some(rest)),
                };
            }
        }
    }

    /// One server-sent event: the `event` field, when the server sent one, and the `data` field.
    ///
    /// `None` at the end of the body. A line the format does not use for data - a comment, an
    /// `id:`, a `retry:` - is skipped, and an event is dispatched on the blank line that ends
    /// it. Several `data` lines join with newlines, the way the format defines. A body that ends
    /// mid-event drops it, which is also what the format says.
    pub fn event(&mut self) -> Result<Option<Event>, String> {
        let mut kind = None;
        let mut id = None;
        let mut data: Vec<String> = Vec::new();
        loop {
            let Some(line) = self.line()? else {
                return Ok(None);
            };
            if line.is_empty() {
                if kind.is_none() && data.is_empty() {
                    continue;
                }
                return Ok(Some(Event {
                    kind,
                    id,
                    data: data.join("\n"),
                }));
            }
            let Some((field, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => kind = Some(value.to_owned()),
                "id" => id = Some(value.to_owned()),
                "data" => data.push(value.to_owned()),
                _ => {}
            }
        }
    }

    /// The whole rest of the body. The body must end; a stream that never ends never returns.
    fn rest(&mut self) -> Result<Vec<u8>, String> {
        while self.fill()? {}
        Ok(std::mem::take(&mut self.pending))
    }

    /// The whole of this answer, for a caller that has no connection to keep.
    ///
    /// A caller that sends one request per message has nothing to reuse the connection for, and
    /// this says so without asking for a [`Client`] to hand it back to.
    pub fn read(mut self) -> Result<Response, String> {
        let body = self.rest()?;
        Ok(Response {
            status: self.status,
            headers: self.headers,
            body,
        })
    }

    /// The whole of this answer, and the connection back where it can be reused.
    ///
    /// This is for an answer that turned out not to be an unending stream. A body that ended at a
    /// clean boundary - its last chunk, or a length that ran out - leaves the connection usable,
    /// so it returns to `client` and that client's next request reuses it. A body that ran to the
    /// end of the connection, or a server that said `Connection: close`, spends it.
    pub fn whole(mut self, client: &mut Client) -> Result<Response, String> {
        let body = self.rest()?;
        let keep = self.reusable();
        let Streamed {
            status,
            headers,
            reader,
            ..
        } = self;
        let response = Response {
            status,
            headers,
            body,
        };
        if keep {
            client.adopt(reader.into_inner());
        }
        Ok(response)
    }

    /// Whether this body ended where the connection can serve a next request.
    fn reusable(&self) -> bool {
        self.body != Body::ToEnd
            && !self
                .headers
                .iter()
                .any(|(k, v)| k == "connection" && v.eq_ignore_ascii_case("close"))
    }
}

/// One server-sent event, as [`Streamed::event`] reads it.
pub struct Event {
    /// The `event:` field, such as `endpoint` or `message`. `None` when the event named none.
    pub kind: Option<String>,
    /// The `id:` field, which a resumable stream takes back as `Last-Event-ID`.
    pub id: Option<String>,
    /// The `data:` field, several lines joined with newlines.
    pub data: String,
}

/// How much one fill of a streaming body reads at a time.
const PIECE: usize = 8192;

/// Read a whole response, leaving the reader on the next one.
fn read_response(reader: BufReader<Stream>) -> Result<(Response, BufReader<Stream>), String> {
    let mut open = Streamed::opening(reader)?;
    let body = open.rest()?;
    let Streamed {
        status,
        headers,
        reader,
        ..
    } = open;
    Ok((
        Response {
            status,
            headers,
            body,
        },
        reader,
    ))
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

    /// A value goes into a query string with its structure characters escaped, so a search term with
    /// an ampersand in it stays one value instead of becoming two parameters.
    #[test]
    fn a_value_encoded_for_a_query_cannot_end_that_value_early() {
        assert_eq!(encode("plain-Text_09.~"), "plain-Text_09.~");
        assert_eq!(encode("a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(encode("Sheet 1!A1:B2"), "Sheet%201%21A1%3AB2");
        assert_eq!(encode("/etc/passwd"), "%2Fetc%2Fpasswd");
        // Multi-byte characters are escaped one byte at a time, which is what UTF-8 in a URL is.
        assert_eq!(encode("\u{e5}"), "%C3%A5");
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

    /// A server that answers `answers` in order on one connection, reading a request before each.
    /// Returns the port to reach it on and the requests it was sent.
    fn server(answers: Vec<Vec<u8>>) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut seen = Vec::new();
            for answer in answers {
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = std::io::Read::read(&mut sock, &mut buf).expect("read");
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                std::io::Write::write_all(&mut sock, &answer).expect("answer");
                seen.push(String::from_utf8_lossy(&request).into_owned());
            }
            seen
        });
        (port, handle)
    }

    /// One chunked body, cut into pieces of `size` bytes so a line can span a chunk boundary.
    fn chunked(body: &str, size: usize) -> Vec<u8> {
        let mut wire = Vec::new();
        for piece in body.as_bytes().chunks(size) {
            wire.extend_from_slice(format!("{:x}\r\n", piece.len()).as_bytes());
            wire.extend_from_slice(piece);
            wire.extend_from_slice(b"\r\n");
        }
        wire.extend_from_slice(b"0\r\n\r\n");
        wire
    }

    /// A server with no length ahead of it answers chunked, and the body must come back whole. The
    /// connection must still serve a second request afterwards.
    #[test]
    fn a_chunked_answer_arrives_whole_and_serves_another_request() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let body = "an answer with more than one chunk";
        let answer = {
            let mut wire =
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n"
                    .to_vec();
            wire.extend(chunked(body, 5));
            wire
        };
        let served = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 4096];
            for _ in 0..2 {
                let mut request = Vec::new();
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = std::io::Read::read(&mut sock, &mut buf).expect("read");
                    request.extend_from_slice(&buf[..n]);
                }
                std::io::Write::write_all(&mut sock, &answer).expect("answer");
            }
        });

        let url = Url::parse(&format!("http://127.0.0.1:{port}/x")).expect("a url");
        let mut client = Client::bare(&url);
        for _ in 0..2 {
            let response = client
                .request("POST", &url, &[], Some("{}"))
                .expect("a response");
            assert_eq!(response.text(), body);
        }
        served.join().expect("the server");
    }

    /// A push stream never ends, so the caller reads events as they arrive. The chunks may split a
    /// line anywhere, and the last event is still the last event.
    #[test]
    fn an_event_stream_gives_each_event_and_ends_at_the_end_of_the_body() {
        let body =
            "event: message\ndata: {\"a\":1}\n\n: keepalive\n\nevent: message\ndata: two\n\n";
        let mut answer = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        answer.extend(chunked(body, 7));
        let second = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
        let (port, served) = server(vec![answer, second]);

        let url = Url::parse(&format!("http://127.0.0.1:{port}/mcp")).expect("a url");
        let mut client = Client::bare(&url);
        let mut stream = client
            .stream("GET", &url, &[("Accept", "text/event-stream")], None)
            .expect("a stream");
        assert!(stream.events());

        let first = stream.event().expect("an event").expect("the first event");
        assert_eq!(first.kind.as_deref(), Some("message"));
        assert_eq!(first.data, "{\"a\":1}");
        let second = stream.event().expect("an event").expect("the second event");
        assert_eq!(second.kind.as_deref(), Some("message"));
        assert_eq!(second.data, "two");
        assert!(stream.event().expect("the end").is_none());

        // The body ended on its final chunk, so the connection comes back and a next request reuses it.
        let response = stream.whole(&mut client).expect("the whole answer");
        assert_eq!(response.status, 200);
        let next = client.request("GET", &url, &[], None).expect("a response");
        assert_eq!(next.text(), "ok");
        assert_eq!(served.join().expect("the server").len(), 2);
    }

    /// The same stream with no length and no chunking: some servers end a body by closing the
    /// connection, and every event must still arrive. This is the shape a legacy MCP event stream
    /// arrives in when the server writes the head and keeps the socket open.
    #[test]
    fn an_event_stream_that_ends_with_the_connection_still_gives_its_events() {
        let answer = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n\
                       event: endpoint\ndata: /messages\n\n\
                       event: message\ndata: two\n\n"
            .to_vec();
        let (port, served) = server(vec![answer]);

        let url = Url::parse(&format!("http://127.0.0.1:{port}/mcp")).expect("a url");
        let mut client = Client::bare(&url);
        let mut stream = client
            .stream("GET", &url, &[("Accept", "text/event-stream")], None)
            .expect("a stream");
        assert!(stream.events());

        let first = stream.event().expect("an event").expect("the first event");
        assert_eq!(first.kind.as_deref(), Some("endpoint"));
        assert_eq!(first.data, "/messages");
        let second = stream.event().expect("an event").expect("the second event");
        assert_eq!(second.data, "two");
        assert!(stream.event().expect("the end").is_none());
        assert_eq!(served.join().expect("the server").len(), 1);
    }

    /// The request a stream sends carries the headers the caller gave, including an `Accept` that
    /// asks for events.
    #[test]
    fn a_stream_sends_the_callers_headers() {
        let answer =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\n\r\n"
                .to_vec();
        let (port, served) = server(vec![answer]);
        let url = Url::parse(&format!("http://127.0.0.1:{port}/mcp")).expect("a url");
        let mut client = Client::bare(&url);
        let _stream = client
            .stream("GET", &url, &[("Accept", "text/event-stream")], None)
            .expect("a stream");
        let requests = served.join().expect("the server");
        assert!(
            requests[0].contains("Accept: text/event-stream\r\n"),
            "{}",
            requests[0]
        );
        // The caller's Accept replaces the default, so the server sees one line.
        assert_eq!(requests[0].matches("Accept:").count(), 1, "{}", requests[0]);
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
