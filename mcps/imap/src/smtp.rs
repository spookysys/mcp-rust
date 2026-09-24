//! Writing a mail message, and handing it to a submission server.
//!
//! Two jobs that belong together because only sending needs both. [`compose`] turns a draft into the
//! bytes of an RFC 5322 message; [`send`] opens an SMTP session and delivers them. The bytes are
//! useful on their own: a draft is composed and appended to the Drafts folder without ever being sent,
//! and a copy of a sent message is what goes into the Sent folder.
//!
//! The password never crosses an unencrypted connection. Port 465 is TLS from the first byte; port 587
//! starts in the clear and must upgrade, and if the server will not, the send fails rather than
//! signing in over plain TCP.
//!
//! One conversation at a time with each submission server. A provider allows a few connections from
//! one address at once and answers the next with `421 too many connections`; an agent that sends ten
//! messages in one turn opens ten at once, which is how that answer was met. A conversation lasts a
//! second or two, so waiting for the one before costs nothing anyone notices, and the count never
//! reaches the limit.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, Mutex};

use net::Stamp;
use net::{Stream, b64};

/// A file to send with a message.
pub struct Attachment {
    pub filename: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// A message about to be composed.
#[derive(Default)]
pub struct Draft {
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub text: Option<String>,
    pub html: Option<String>,
    pub reply_to: Option<String>,
    /// The `Message-ID` this is a reply to, which is what keeps a thread together.
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub attachments: Vec<Attachment>,
}

impl Draft {
    /// Everybody the message goes to, which is who the SMTP server is told about.
    ///
    /// The BCC list is here and not in the headers: that is the whole of what "blind" means, and a BCC
    /// header left in the message would show every hidden recipient to every other one.
    pub fn recipients(&self) -> Vec<String> {
        self.to
            .iter()
            .chain(&self.cc)
            .chain(&self.bcc)
            .map(|address| crate::mail::bare_address(address))
            .filter(|address| !address.is_empty())
            .collect()
    }
}

/// Turn a draft into the bytes of a message, and the `Message-ID` it was given.
pub fn compose(draft: &Draft) -> Result<(String, Vec<u8>), String> {
    if draft.from.trim().is_empty() {
        return Err("the message has no sender".to_owned());
    }
    let message_id = new_message_id(&draft.from)?;

    let mut head = String::new();
    head.push_str(&format!("Date: {}\r\n", Stamp::now().rfc5322()));
    head.push_str(&format!("Message-ID: <{message_id}>\r\n"));
    head.push_str(&address_header("From", std::slice::from_ref(&draft.from)));
    head.push_str(&address_header("To", &draft.to));
    head.push_str(&address_header("Cc", &draft.cc));
    if let Some(reply_to) = &draft.reply_to {
        head.push_str(&address_header("Reply-To", std::slice::from_ref(reply_to)));
    }
    head.push_str(&format!("Subject: {}\r\n", encode_header(&draft.subject)));
    if let Some(parent) = &draft.in_reply_to {
        head.push_str(&format!(
            "In-Reply-To: <{}>\r\n",
            crate::mail::bare_id(parent)
        ));
    }
    if !draft.references.is_empty() {
        let chain: Vec<String> = draft
            .references
            .iter()
            .map(|id| format!("<{}>", crate::mail::bare_id(id)))
            .collect();
        head.push_str(&format!("References: {}\r\n", chain.join(" ")));
    }
    head.push_str("MIME-Version: 1.0\r\n");

    let body = build_body(draft)?;
    let mut message = head.into_bytes();
    message.extend_from_slice(&body);
    Ok((message_id, message))
}

/// The content headers and the body, in whichever of the three shapes the draft needs.
fn build_body(draft: &Draft) -> Result<Vec<u8>, String> {
    let text = draft.text.clone().unwrap_or_default();
    let content = match (&draft.html, draft.text.is_some()) {
        // Both formats: a client shows whichever it prefers, and they are listed worst first.
        (Some(html), true) => {
            let boundary = boundary()?;
            let mut out =
                format!("Content-Type: multipart/alternative; boundary=\"{boundary}\"\r\n\r\n")
                    .into_bytes();
            out.extend_from_slice(&piece(&boundary, "text/plain; charset=utf-8", &text));
            out.extend_from_slice(&piece(&boundary, "text/html; charset=utf-8", html));
            out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
            out
        }
        (Some(html), false) => single("text/html; charset=utf-8", html),
        _ => single("text/plain; charset=utf-8", &text),
    };

    if draft.attachments.is_empty() {
        return Ok(content);
    }

    // With attachments the whole of the above becomes the first part of a mixed message.
    let boundary = boundary()?;
    let mut out =
        format!("Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n").into_bytes();
    out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    out.extend_from_slice(&content);
    for attachment in &draft.attachments {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(
            format!(
                "Content-Type: {}; {}\r\n\
                 Content-Disposition: attachment; {}\r\n\
                 Content-Transfer-Encoding: base64\r\n\r\n",
                attachment.mime,
                filename_param("name", &attachment.filename),
                filename_param("filename", &attachment.filename),
            )
            .as_bytes(),
        );
        out.extend_from_slice(b64::encode_wrapped(&attachment.bytes, 76).as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Ok(out)
}

/// A body with no parts: the content headers and then the text.
fn single(content_type: &str, text: &str) -> Vec<u8> {
    // `encode_quoted_printable` already ends the body with one CRLF, which is the one a following
    // boundary needs. Adding another here puts a blank line at the end of every part.
    format!(
        "Content-Type: {content_type}\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n{}",
        encode_quoted_printable(text)
    )
    .into_bytes()
}

/// One part of a multipart body.
fn piece(boundary: &str, content_type: &str, text: &str) -> Vec<u8> {
    let mut out = format!("--{boundary}\r\n").into_bytes();
    out.extend_from_slice(&single(content_type, text));
    out
}

/// An address header, or nothing at all when there are no addresses.
///
/// An empty `Cc:` is not the same as no `Cc:`, and some servers refuse the first.
fn address_header(name: &str, addresses: &[String]) -> String {
    let written: Vec<String> = addresses
        .iter()
        .map(|address| address.trim())
        .filter(|address| !address.is_empty())
        .map(encode_address)
        .collect();
    if written.is_empty() {
        return String::new();
    }
    format!("{name}: {}\r\n", written.join(", "))
}

/// Encode the display name of an address, leaving the address itself alone.
///
/// `Grüße <a@b.c>` has to go as `=?utf-8?B?...?= <a@b.c>`: the address is ASCII by definition, and
/// encoding the whole string would make the address unreadable to the server.
fn encode_address(address: &str) -> String {
    match (address.find('<'), address.rfind('>')) {
        (Some(open), Some(close)) if close > open => {
            let name = address[..open].trim().trim_matches('"');
            let inside = &address[open..=close];
            if name.is_empty() {
                inside.to_owned()
            } else {
                format!("{} {inside}", encode_name(name))
            }
        }
        _ => address.to_owned(),
    }
}

/// A display name as a header carries it. Plain words stay as they are. A name that is not ASCII, or
/// that could break the header, goes as encoded words, which are atoms and need no quoting. Any other
/// ASCII name goes as a quoted string: `Paege, Manuela <m@example.org>` written bare reads as two
/// addresses.
fn encode_name(name: &str) -> String {
    let plain =
        |c: char| c.is_ascii_alphanumeric() || c == ' ' || "!#$%&'*+-/=?^_`{|}~".contains(c);
    if name.chars().all(plain) {
        return name.to_owned();
    }
    if !name.is_ascii() || name.contains(['\r', '\n']) {
        return encode_header(name);
    }
    let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// One MIME parameter carrying a filename, in the form that keeps the whole name.
///
/// A plain-ASCII name goes in a quoted-string, with `"` and `\` escaped so neither ends it early. A
/// name with a non-ASCII or control byte cannot go in a quoted-string, and RFC 2047 forbids an encoded
/// word in a parameter, so it takes the RFC 2231 extended form: `name*=UTF-8''` and then the bytes,
/// with everything outside a small safe set percent-encoded. `mime::param` reads both forms back, so
/// what this backend sends, it can also receive.
fn filename_param(name: &str, value: &str) -> String {
    if value.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
        return format!("{name}=\"{escaped}\"");
    }
    let mut encoded = String::new();
    for &byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("{name}*=UTF-8''{encoded}")
}

/// Write a header value, as an RFC 2047 encoded word when it is not plain ASCII.
///
/// The word is split so no line runs past 75 characters, and it is split on character boundaries so a
/// multi-byte character is never cut in half between two words.
fn encode_header(value: &str) -> String {
    if value.is_ascii() && !value.contains(['\r', '\n']) {
        return value.to_owned();
    }
    // 45 bytes encode to 60 base64 characters, which leaves room for the `=?utf-8?B?` and `?=` around
    // them inside the 75-character limit.
    const CHUNK: usize = 45;
    let bytes = value.as_bytes();
    let mut words = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let mut end = (at + CHUNK).min(bytes.len());
        while end > at && !value.is_char_boundary(end) {
            end -= 1;
        }
        words.push(format!("=?utf-8?B?{}?=", b64::encode(&bytes[at..end])));
        at = end;
    }
    words.join("\r\n ")
}

/// Encode text as quoted-printable: readable where it is ASCII, escaped where it is not.
fn encode_quoted_printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut column = 0usize;

    for line in text.replace("\r\n", "\n").split('\n') {
        let mut written = String::new();
        for byte in line.as_bytes() {
            // A literal `=`, anything outside printable ASCII, and a tab all have to be escaped.
            let escaped = match byte {
                b'=' | 0x00..=0x08 | 0x0b..=0x1f | 0x7f..=0xff => Some(format!("={byte:02X}")),
                _ => None,
            };
            let piece = escaped.unwrap_or_else(|| char::from(*byte).to_string());
            // A quoted-printable line may not run past 76 characters, and the soft break that keeps it
            // short is a trailing `=`.
            if column + piece.len() > 74 {
                written.push_str("=\r\n");
                column = 0;
            }
            column += piece.len();
            written.push_str(&piece);
        }
        // A space at the end of a line would be eaten in transit, so it is escaped.
        if written.ends_with(' ') {
            written.pop();
            written.push_str("=20");
        }
        out.push_str(&written);
        out.push_str("\r\n");
        column = 0;
    }
    // The split above adds one line ending too many for text that already ended with one.
    if out.ends_with("\r\n\r\n") {
        out.truncate(out.len() - 2);
    }
    out
}

/// A boundary no message body could contain by accident.
fn boundary() -> Result<String, String> {
    let mut bytes = [0u8; 12];
    read_random(&mut bytes)?;
    Ok(format!(
        "--mcp-{}",
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}

/// A `Message-ID`, whose right-hand side is the sender's own domain, as RFC 5322 requires.
fn new_message_id(from: &str) -> Result<String, String> {
    let address = crate::mail::bare_address(from);
    let domain = address
        .rsplit_once('@')
        .map(|(_, domain)| domain)
        .filter(|domain| !domain.is_empty())
        .unwrap_or("localhost");
    let mut bytes = [0u8; 16];
    read_random(&mut bytes)?;
    Ok(format!(
        "{}.{}@{domain}",
        Stamp::now().unix(),
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}

fn read_random(into: &mut [u8]) -> Result<(), String> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(into))
        .map_err(|e| format!("cannot read random bytes: {e}"))
}

/// One lock per submission server, so that sends to the same one take turns. See the module doc.
static TURNS: Mutex<BTreeMap<String, Arc<Mutex<()>>>> = Mutex::new(BTreeMap::new());

/// The lock for one submission server, made on first use.
fn turn(host: &str) -> Arc<Mutex<()>> {
    mcp::lock(&TURNS, "the submission turns")
        .entry(host.to_owned())
        .or_default()
        .clone()
}

/// Hand a composed message to a submission server.
pub fn send(
    host: &str,
    port: u16,
    user: &str,
    password: &str,
    sender: &str,
    recipients: &[String],
    message: &[u8],
) -> Result<(), String> {
    if recipients.is_empty() {
        return Err("the message names nobody to send it to".to_owned());
    }

    let slot = turn(host);
    let _turn = slot
        .lock()
        .unwrap_or_else(|_| mcp::poisoned("a submission turn"));

    // Port 465 is TLS from the first byte. Everything else starts in the clear and must upgrade.
    let stream = if port == 465 {
        Stream::connect_tls(host, port)?
    } else {
        Stream::connect(host, port)?
    };
    let mut session = Smtp {
        stream: BufReader::new(stream),
        extensions: Vec::new(),
    };

    session.expect(220, "the greeting")?;
    session.hello(host)?;

    if !session.stream.get_ref().is_encrypted() {
        if !session.has("STARTTLS") {
            return Err(format!(
                "{host}:{port} offers no STARTTLS, so the password would go over the network in the \
                 clear. Use port 465, or a server that supports STARTTLS."
            ));
        }
        session.say("STARTTLS")?;
        session.expect(220, "the answer to STARTTLS")?;
        session.upgrade(host)?;
        // The extension list from before the upgrade cannot be trusted, so ask again.
        session.hello(host)?;
    }

    session.authenticate(user, password)?;

    session.say(&format!(
        "MAIL FROM:<{}>",
        crate::mail::bare_address(sender)
    ))?;
    session.expect(250, "the sender")?;
    for recipient in recipients {
        session.say(&format!("RCPT TO:<{recipient}>"))?;
        session
            .expect(250, "a recipient")
            .map_err(|e| format!("{host} refused `{recipient}`: {e}"))?;
    }

    session.say("DATA")?;
    session.expect(354, "the go-ahead to send the message")?;
    session.write_all(&dot_stuff(message))?;
    session.write_all(b"\r\n.\r\n")?;
    session.expect(250, "the message")?;

    // The server has taken the message by this point, so a failure here changes nothing.
    let _ = session.say("QUIT");
    Ok(())
}

/// One SMTP conversation.
struct Smtp {
    stream: BufReader<Stream>,
    extensions: Vec<String>,
}

impl Smtp {
    fn has(&self, extension: &str) -> bool {
        self.extensions
            .iter()
            .any(|have| have.starts_with(&extension.to_ascii_uppercase()))
    }

    fn hello(&mut self, host: &str) -> Result<(), String> {
        // The name given here should be ours, not the server's, but a submission server does not check
        // it and no better name is available to a daemon behind a router.
        self.say(&format!("EHLO {host}"))?;
        let (code, lines) = self.reply()?;
        if code != 250 {
            return Err(format!("{host} would not say hello: {}", lines.join(" ")));
        }
        // The first line is the greeting; the rest name the extensions.
        self.extensions = lines
            .iter()
            .skip(1)
            .map(|line| line.trim().to_ascii_uppercase())
            .collect();
        Ok(())
    }

    fn upgrade(&mut self, host: &str) -> Result<(), String> {
        if !self.stream.buffer().is_empty() {
            return Err(
                "the server sent data before the TLS handshake; refusing to continue".to_owned(),
            );
        }
        let placeholder = Stream::Plain(
            std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|listener| {
                    let address = listener.local_addr()?;
                    std::net::TcpStream::connect(address)
                })
                .map_err(|e| {
                    format!("cannot make a placeholder socket for the TLS upgrade: {e}")
                })?,
        );
        let plain = std::mem::replace(&mut self.stream, BufReader::new(placeholder));
        self.stream = BufReader::new(plain.into_inner().upgrade(host)?);
        Ok(())
    }

    /// Sign in, preferring `PLAIN` and falling back to `LOGIN` for the servers that only have that.
    fn authenticate(&mut self, user: &str, password: &str) -> Result<(), String> {
        if !self.stream.get_ref().is_encrypted() {
            return Err("refusing to send the password over an unencrypted connection".to_owned());
        }

        if self.has("AUTH") && self.extensions.iter().any(|e| e.contains("PLAIN")) {
            let secret = b64::encode(format!("\0{user}\0{password}").as_bytes());
            self.say(&format!("AUTH PLAIN {secret}"))?;
        } else {
            self.say("AUTH LOGIN")?;
            self.expect(334, "the request for a user name")?;
            self.say(&b64::encode(user.as_bytes()))?;
            self.expect(334, "the request for a password")?;
            self.say(&b64::encode(password.as_bytes()))?;
        }

        let (code, lines) = self.reply()?;
        if code != 235 {
            // The server's own words are what a person needs here: many providers answer with a link
            // to the page where an application password is made.
            return Err(format!(
                "{user} could not sign in to send: {}",
                lines.join(" ")
            ));
        }
        Ok(())
    }

    fn say(&mut self, line: &str) -> Result<(), String> {
        self.write_all(format!("{line}\r\n").as_bytes())
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), String> {
        let stream = self.stream.get_mut();
        stream
            .write_all(bytes)
            .and_then(|()| stream.flush())
            .map_err(|e| format!("cannot send to the mail server: {e}"))
    }

    fn expect(&mut self, wanted: u16, what: &str) -> Result<(), String> {
        let (code, lines) = self.reply()?;
        if code != wanted {
            return Err(format!(
                "the mail server refused {what}: {} {}",
                code,
                lines.join(" ").trim()
            ));
        }
        Ok(())
    }

    /// Read one reply, which may be several lines: `250-EXTENSION` continues, `250 EXTENSION` ends.
    fn reply(&mut self) -> Result<(u16, Vec<String>), String> {
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            let read = self
                .stream
                .read_line(&mut line)
                .map_err(|e| format!("the connection to the mail server failed: {e}"))?;
            if read == 0 {
                return Err("the mail server closed the connection".to_owned());
            }
            let line = line.trim_end();
            if line.len() < 3 {
                return Err(format!(
                    "the mail server answered `{line}`, which is not a reply"
                ));
            }
            let code: u16 = line[..3].parse().unwrap_or(0);
            lines.push(line[3..].trim_start_matches(['-', ' ']).to_owned());
            if line.as_bytes().get(3) != Some(&b'-') {
                return Ok((code, lines));
            }
        }
    }
}

/// Escape a line that starts with a dot, which would otherwise end the message early.
fn dot_stuff(message: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(message.len() + 16);
    let mut at_line_start = true;
    for byte in message {
        if at_line_start && *byte == b'.' {
            out.push(b'.');
        }
        out.push(*byte);
        at_line_start = *byte == b'\n';
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mime;

    fn plain_draft() -> Draft {
        Draft {
            from: "Ann <ann@example.org>".to_owned(),
            to: vec!["bob@example.net".to_owned()],
            subject: "Hallo".to_owned(),
            text: Some("Guten Tag".to_owned()),
            ..Draft::default()
        }
    }

    /// What is composed must read back through the same MIME parser the incoming mail uses. That is
    /// the strongest check available without a server.
    #[test]
    fn a_composed_message_reads_back_through_the_mime_parser() {
        let draft = Draft {
            subject: "Grüße aus München".to_owned(),
            text: Some("Erste Zeile\nZweite Zeile mit ö, ä und ß".to_owned()),
            ..plain_draft()
        };
        let (id, bytes) = compose(&draft).expect("a message");
        let message = mime::parse(&bytes);

        assert_eq!(
            message.headers.text("subject").as_deref(),
            Some("Grüße aus München")
        );
        assert_eq!(
            message.headers.get("message-id"),
            Some(format!("<{id}>").as_str())
        );
        assert_eq!(
            message.plain().as_deref(),
            Some("Erste Zeile\r\nZweite Zeile mit ö, ä und ß\r\n")
        );
        // The From header keeps the address readable and encodes only the display name.
        let from = message.headers.get("from").expect("a from header");
        assert!(from.ends_with("<ann@example.org>"), "{from}");
    }

    #[test]
    fn a_message_with_text_html_and_an_attachment_has_all_three() {
        let draft = Draft {
            html: Some("<p>Guten Tag</p>".to_owned()),
            attachments: vec![Attachment {
                filename: "Rechnung Grüße.pdf".to_owned(),
                mime: "application/pdf".to_owned(),
                bytes: b"%PDF-1.4\n".to_vec(),
            }],
            ..plain_draft()
        };
        let (_, bytes) = compose(&draft).expect("a message");
        let message = mime::parse(&bytes);

        // Inside a multipart the CRLF before a boundary belongs to the boundary, so a part's text
        // ends without one.
        assert_eq!(message.plain().as_deref(), Some("Guten Tag"));
        assert_eq!(message.html().as_deref(), Some("<p>Guten Tag</p>"));

        let attachments = message.attachments();
        assert_eq!(attachments.len(), 1);
        assert_eq!(
            attachments[0].filename.as_deref(),
            Some("Rechnung Grüße.pdf")
        );
        assert_eq!(attachments[0].body, b"%PDF-1.4\n");
    }

    /// The header this file exists to get right: BCC recipients are told to the server and never
    /// written into the message, because otherwise every one of them sees the others.
    #[test]
    fn bcc_reaches_the_server_but_never_the_message() {
        let draft = Draft {
            cc: vec!["cc@example.net".to_owned()],
            bcc: vec!["hidden@example.net".to_owned()],
            ..plain_draft()
        };
        let (_, bytes) = compose(&draft).expect("a message");
        let message = mime::parse(&bytes);

        assert_eq!(message.headers.get("cc"), Some("cc@example.net"));
        assert_eq!(
            message.headers.get("bcc"),
            None,
            "a BCC header would expose the recipient"
        );
        assert!(
            !String::from_utf8_lossy(&bytes).contains("hidden@example.net"),
            "the hidden address appears in the message"
        );
        assert_eq!(
            draft.recipients(),
            ["bob@example.net", "cc@example.net", "hidden@example.net"]
        );
    }

    #[test]
    fn a_reply_carries_the_headers_that_keep_a_thread_together() {
        let draft = Draft {
            in_reply_to: Some("<parent@example.net>".to_owned()),
            references: vec![
                "grandparent@example.net".to_owned(),
                "<parent@example.net>".to_owned(),
            ],
            ..plain_draft()
        };
        let (_, bytes) = compose(&draft).expect("a message");
        let message = mime::parse(&bytes);

        assert_eq!(
            message.headers.get("in-reply-to"),
            Some("<parent@example.net>")
        );
        assert_eq!(
            message.headers.get("references"),
            Some("<grandparent@example.net> <parent@example.net>")
        );
    }

    /// A display name with a comma or a dot in it is a quoted string in the header, or a reader takes
    /// it for two addresses. Plain words stay bare, and a name that is not ASCII goes as encoded
    /// words, which need no quotes. What is written reads back as one address.
    #[test]
    fn a_display_name_is_quoted_when_it_needs_to_be() {
        assert_eq!(
            address_header("To", &["Ann Example <ann@example.org>".to_owned()]),
            "To: Ann Example <ann@example.org>\r\n"
        );
        assert_eq!(
            address_header("To", &["\"Paege, Manuela\" <m@example.org>".to_owned()]),
            "To: \"Paege, Manuela\" <m@example.org>\r\n"
        );
        assert_eq!(
            address_header("To", &["Dr. Who <who@example.org>".to_owned()]),
            "To: \"Dr. Who\" <who@example.org>\r\n"
        );
        assert_eq!(
            address_header("To", &["Grüße, Ann <ann@example.org>".to_owned()]),
            "To: =?utf-8?B?R3LDvMOfZSwgQW5u?= <ann@example.org>\r\n"
        );

        let draft = Draft {
            to: vec!["\"Paege, Manuela\" <m@example.org>".to_owned()],
            ..plain_draft()
        };
        let (_, bytes) = compose(&draft).expect("a message");
        let message = mime::parse(&bytes);
        assert_eq!(
            crate::mail::addresses(message.headers.get("to")),
            vec!["\"Paege, Manuela\" <m@example.org>"]
        );
    }

    /// An empty header is not the same as no header, and a server may refuse the first.
    #[test]
    fn a_header_with_no_addresses_is_left_out() {
        assert_eq!(address_header("Cc", &[]), "");
        assert_eq!(address_header("Cc", &["  ".to_owned()]), "");
        assert_eq!(address_header("To", &["a@b.c".to_owned()]), "To: a@b.c\r\n");
    }

    #[test]
    fn quoted_printable_survives_the_round_trip_and_keeps_its_lines_short() {
        let awkward = format!("{}\nGrüße = 100%\ntrailing space \n", "x".repeat(200));
        let encoded = encode_quoted_printable(&awkward);
        assert!(
            encoded.lines().all(|line| line.len() <= 76),
            "a line ran past the limit: {encoded:?}"
        );

        let decoded = mime::decode_quoted_printable(encoded.as_bytes());
        assert_eq!(
            String::from_utf8_lossy(&decoded).replace("\r\n", "\n"),
            awkward.trim_end_matches('\n').to_owned() + "\n"
        );
    }

    /// A line of the message that starts with a dot would end the message early.
    #[test]
    fn a_leading_dot_is_escaped_so_the_message_does_not_end_early() {
        assert_eq!(dot_stuff(b"a\r\n.\r\nb"), b"a\r\n..\r\nb");
        assert_eq!(dot_stuff(b".hidden"), b"..hidden");
        assert_eq!(dot_stuff(b"no dots here"), b"no dots here");
    }

    #[test]
    fn sends_to_one_server_share_a_turn_and_servers_do_not() {
        assert!(Arc::ptr_eq(
            &turn("smtp.example.org"),
            &turn("smtp.example.org")
        ));
        assert!(!Arc::ptr_eq(
            &turn("smtp.example.org"),
            &turn("smtp.example.net")
        ));
    }

    #[test]
    fn a_message_id_is_unique_and_uses_the_senders_domain() {
        let one = new_message_id("Ann <ann@example.org>").expect("an id");
        let two = new_message_id("Ann <ann@example.org>").expect("another");
        assert!(one.ends_with("@example.org"), "{one}");
        assert_ne!(one, two);
        // A sender with no domain still yields something a server will accept.
        assert!(
            new_message_id("nobody")
                .expect("an id")
                .ends_with("@localhost")
        );
    }

    /// A long non-ASCII subject splits into several encoded words, and never mid-character.
    #[test]
    fn a_long_subject_splits_on_character_boundaries() {
        let long = "Grüße ".repeat(30);
        let encoded = encode_header(&long);
        assert!(
            encoded.split("\r\n ").all(|word| word.len() <= 76),
            "an encoded word ran past the limit: {encoded}"
        );
        assert_eq!(mime::decode_words(&encoded.replace("\r\n ", " ")), long);
    }

    #[test]
    fn an_ascii_header_is_left_exactly_as_written() {
        assert_eq!(encode_header("Invoice 2026-08"), "Invoice 2026-08");
        assert_eq!(
            encode_address("Ann <ann@example.org>"),
            "Ann <ann@example.org>"
        );
        assert_eq!(encode_address("bare@example.org"), "bare@example.org");
    }

    /// A plain name is a quoted-string with a quote or backslash escaped, so neither ends it early. A
    /// name with a non-ASCII byte takes the RFC 2231 extended form, which `mime::param` reads back.
    #[test]
    fn a_filename_is_a_quoted_string_or_an_extended_parameter() {
        assert_eq!(
            filename_param("filename", "invoice.pdf"),
            "filename=\"invoice.pdf\""
        );
        assert_eq!(
            filename_param("filename", "in\"voice.pdf"),
            "filename=\"in\\\"voice.pdf\""
        );
        assert_eq!(filename_param("name", "a\\b.pdf"), "name=\"a\\\\b.pdf\"");
        assert_eq!(
            filename_param("filename", "Grüße.pdf"),
            "filename*=UTF-8''Gr%C3%BC%C3%9Fe.pdf"
        );
    }
}
