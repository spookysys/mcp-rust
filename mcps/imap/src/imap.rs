//! An IMAP4rev1 client: the commands this backend sends, and the reader that makes sense of the
//! answers.
//!
//! IMAP is a line protocol with two complications. A server may answer with a literal - a byte count
//! followed by exactly that many bytes, which may hold anything including newlines - so a response
//! cannot be read a line at a time without first knowing where the literals are. And a server sends
//! untagged responses at any moment, including ones nobody asked for, so a command is finished not by
//! the next line but by the line carrying its own tag.
//!
//! Both are handled once, in [`Session::command`]. Above it, a command is a string in and a list of
//! parsed responses out.
//!
//! Mailbox names are the third thing that catches people. IMAP spells a non-ASCII folder name in a
//! variant of UTF-7, so a German mailbox arrives as `Gel&APY-schte Objekte`. Every name that goes out
//! is encoded and every name that comes back is decoded, here, so nothing above this file ever sees
//! one.

use std::io::{BufRead, BufReader, Read, Write};

use net::Stream;

/// One piece of an IMAP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// A bare word: a flag, a number, a keyword such as `FETCH`.
    Atom(String),
    /// A quoted string or a literal. Held as bytes because a literal may be a message body.
    Text(Vec<u8>),
    List(Vec<Item>),
    Nil,
}

impl Item {
    /// The item as text, whatever shape it arrived in. `NIL` reads as empty.
    pub fn text(&self) -> String {
        match self {
            Item::Atom(atom) => atom.clone(),
            Item::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            Item::Nil => String::new(),
            Item::List(_) => String::new(),
        }
    }

    /// The item as a whole number, when it is one.
    pub fn number(&self) -> Option<u32> {
        match self {
            Item::Atom(atom) => atom.parse().ok(),
            _ => None,
        }
    }

    /// The items inside, when this is a list.
    pub fn list(&self) -> &[Item] {
        match self {
            Item::List(items) => items,
            _ => &[],
        }
    }

    /// The bytes, for a literal that is a message body rather than text.
    pub fn bytes(&self) -> &[u8] {
        match self {
            Item::Text(bytes) => bytes,
            _ => &[],
        }
    }
}

/// A piece of a command: text written as it is, or bytes sent as a literal.
pub enum Piece<'a> {
    Raw(&'a str),
    Literal(&'a [u8]),
}

/// One untagged response, already parsed.
#[derive(Debug, Clone)]
pub struct Line(pub Vec<Item>);

impl Line {
    /// The word that says what kind of response this is.
    ///
    /// Most responses put it first (`CAPABILITY`, `LIST`, `STATUS`), but the message ones put a number
    /// there and the word second (`* 12 FETCH`), so both positions are checked.
    pub fn keyword(&self) -> String {
        let first = self
            .0
            .first()
            .map(Item::text)
            .unwrap_or_default()
            .to_ascii_uppercase();
        if first.parse::<u32>().is_ok() {
            return self
                .0
                .get(1)
                .map(Item::text)
                .unwrap_or_default()
                .to_ascii_uppercase();
        }
        first
    }

    /// Every item after the keyword.
    pub fn rest(&self) -> &[Item] {
        let numbered = self.0.first().is_some_and(|item| item.number().is_some());
        &self.0[usize::from(numbered) + 1..]
    }
}

/// A connection to one IMAP account, with a mailbox possibly selected.
pub struct Session {
    stream: BufReader<Stream>,
    tag: u32,
    capabilities: Vec<String>,
    /// The mailbox `SELECT` last opened, so selecting it again can be skipped.
    selected: Option<String>,
    /// The flags the selected mailbox says it can store permanently, which is what tells you whether a
    /// custom keyword will survive.
    permanent: Vec<String>,
}

impl Session {
    /// Open a connection and sign in.
    ///
    /// Port 993 is TLS from the first byte, which is what every provider here uses. Port 143 starts in
    /// the clear and is upgraded with `STARTTLS`; if the server will not upgrade, the connection is
    /// dropped rather than sending the password over it.
    pub fn connect(host: &str, port: u16, user: &str, password: &str) -> Result<Session, String> {
        let stream = if port == 143 {
            Stream::connect(host, port)?
        } else {
            Stream::connect_tls(host, port)?
        };

        let mut session = Session {
            stream: BufReader::new(stream),
            tag: 0,
            capabilities: Vec::new(),
            selected: None,
            permanent: Vec::new(),
        };

        // The greeting. `* PREAUTH` means the server has already signed us in, which no provider here
        // does but which costs one branch to honour.
        let greeting = session.read_response()?;
        let already = greeting.first().is_some_and(|line| {
            line.0
                .first()
                .map(Item::text)
                .unwrap_or_default()
                .eq_ignore_ascii_case("PREAUTH")
        });

        session.capabilities()?;
        if port == 143 {
            if !session.can("STARTTLS") {
                return Err(format!(
                    "{host}:{port} offers no STARTTLS, so the password would go over the network in \
                     the clear. Use port 993."
                ));
            }
            session.command("STARTTLS")?;
            session.upgrade(host)?;
            // The capabilities before an upgrade are not to be trusted; ask again over the encrypted
            // connection, which is what RFC 3501 requires.
            session.capabilities.clear();
            session.capabilities()?;
        }

        if !already {
            session.login(user, password)?;
        }
        Ok(session)
    }

    /// Whether the server advertises something.
    pub fn can(&self, capability: &str) -> bool {
        self.capabilities
            .iter()
            .any(|have| have == &capability.to_ascii_uppercase())
    }

    fn capabilities(&mut self) -> Result<(), String> {
        let lines = self.command("CAPABILITY")?;
        for line in lines.iter().filter(|line| line.keyword() == "CAPABILITY") {
            self.capabilities.extend(
                line.rest()
                    .iter()
                    .map(|item| item.text().to_ascii_uppercase()),
            );
        }
        Ok(())
    }

    fn upgrade(&mut self, host: &str) -> Result<(), String> {
        // Everything buffered was read before the upgrade, and after `STARTTLS` there must be nothing
        // buffered: anything there would be an injection from before the handshake.
        if !self.stream.buffer().is_empty() {
            return Err(
                "the server sent data before the TLS handshake; refusing to continue".to_owned(),
            );
        }
        let plain = std::mem::replace(&mut self.stream, BufReader::new(Stream::Plain(fake()?)));
        self.stream = BufReader::new(plain.into_inner().upgrade(host)?);
        Ok(())
    }

    fn login(&mut self, user: &str, password: &str) -> Result<(), String> {
        // A password may hold anything, so it goes as a literal rather than as a quoted string: no
        // escaping to get wrong, and no length limit.
        let lines = self
            .pieces(&[
                Piece::Raw(&format!("LOGIN {} ", quoted(user))),
                Piece::Literal(password.as_bytes()),
            ])
            .map_err(|e| {
                // The server's own words are the useful part here - "authentication failed", "application
                // password required" - so they are kept rather than replaced.
                format!("{user} could not sign in: {e}")
            })?;
        // Some servers send the post-login capabilities unasked, and they replace the ones from before.
        for line in lines.iter().filter(|line| line.keyword() == "CAPABILITY") {
            self.capabilities = line
                .rest()
                .iter()
                .map(|item| item.text().to_ascii_uppercase())
                .collect();
        }
        Ok(())
    }

    /// Send a command and read every response up to its tagged completion.
    pub fn command(&mut self, command: &str) -> Result<Vec<Line>, String> {
        let tag = self.next_tag();
        self.write(format!("{tag} {command}\r\n").as_bytes())?;
        self.finish(&tag)
    }

    /// Send a command built of literal and non-literal pieces.
    ///
    /// A literal is how anything that is not plain ASCII reaches the server: a password, a message
    /// being appended, a search for a subject with an umlaut in it. The server normally answers `+`
    /// before each one, and this waits for that. A server advertising `LITERAL+` takes them all in one
    /// go, which turns a search with three terms from four round trips into one.
    pub fn pieces(&mut self, pieces: &[Piece]) -> Result<Vec<Line>, String> {
        let plus = self.can("LITERAL+");
        // `LITERAL-` is the same thing with a ceiling: RFC 7888 lets a server that advertises it
        // refuse an unprompted literal over 4096 bytes, and Gmail advertises it.
        let minus = self.can("LITERAL-");
        let tag = self.next_tag();
        let mut line: Vec<u8> = format!("{tag} ").into_bytes();

        for piece in pieces {
            match piece {
                Piece::Raw(text) => line.extend_from_slice(text.as_bytes()),
                Piece::Literal(bytes) => {
                    let unprompted = plus || (minus && bytes.len() <= 4096);
                    let marker = if unprompted { "+}" } else { "}" };
                    line.extend_from_slice(format!("{{{}{marker}\r\n", bytes.len()).as_bytes());
                    if unprompted {
                        line.extend_from_slice(bytes);
                        continue;
                    }
                    // Send what is built so far and wait to be asked for the bytes.
                    self.write(&line)?;
                    line.clear();
                    let ready = self.read_line()?;
                    if !ready.starts_with(b"+") {
                        return Err(clean(
                            String::from_utf8_lossy(&ready)
                                .trim()
                                .split_once(' ')
                                .map_or("", |(_, rest)| rest),
                        ));
                    }
                    line.extend_from_slice(bytes);
                }
            }
        }

        line.extend_from_slice(b"\r\n");
        self.write(&line)?;
        self.finish(&tag)
    }

    /// Read until the tagged line, and turn a `NO` or `BAD` into an error.
    fn finish(&mut self, tag: &str) -> Result<Vec<Line>, String> {
        let mut untagged = Vec::new();
        loop {
            let raw = self.read_logical_line()?;
            let text = String::from_utf8_lossy(&raw);
            let trimmed = text.trim_start();

            if let Some(rest) = trimmed.strip_prefix(tag) {
                let rest = rest.trim_start();
                let (status, detail) = rest.split_once(' ').unwrap_or((rest, ""));
                return match status.to_ascii_uppercase().as_str() {
                    "OK" => Ok(untagged),
                    // NO is a refusal the caller can act on; BAD is this client sending nonsense.
                    // Both come back as the server's own words, which are what a person needs.
                    _ => Err(clean(detail)),
                };
            }
            if trimmed.starts_with('*') {
                untagged.push(Line(parse_items(
                    &raw[raw.iter().position(|b| *b == b'*').unwrap_or(0) + 1..],
                )));
            }
            // A `+` here is a continuation nobody asked for. Ignoring it would deadlock, so it ends the
            // command rather than looping until the read timeout.
            else if trimmed.starts_with('+') {
                return Err("the server asked for more input in the middle of a command".to_owned());
            }
        }
    }

    /// Read one response, following any literals it carries.
    fn read_logical_line(&mut self) -> Result<Vec<u8>, String> {
        let mut whole = self.read_line()?;
        // A literal is announced as `{123}` at the very end of the line. Anything else in braces is
        // ordinary text, so only the end of the line is checked.
        while let Some(size) = literal_size(&whole) {
            let mut bytes = vec![0; size];
            self.stream
                .read_exact(&mut bytes)
                .map_err(|e| format!("a literal of {size} bytes stopped early: {e}"))?;
            whole.extend_from_slice(&bytes);
            // The rest of the response continues after the literal, on the same logical line.
            whole.extend_from_slice(&self.read_line()?);
        }
        Ok(whole)
    }

    fn read_line(&mut self) -> Result<Vec<u8>, String> {
        let mut line = Vec::new();
        let read = self
            .stream
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("the connection to the mail server failed: {e}"))?;
        if read == 0 {
            return Err("the mail server closed the connection".to_owned());
        }
        Ok(line)
    }

    fn read_response(&mut self) -> Result<Vec<Line>, String> {
        let raw = self.read_logical_line()?;
        let from = raw.iter().position(|b| *b == b'*').map_or(0, |at| at + 1);
        Ok(vec![Line(parse_items(&raw[from..]))])
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        let stream = self.stream.get_mut();
        stream
            .write_all(bytes)
            .and_then(|()| stream.flush())
            .map_err(|e| format!("cannot send to the mail server: {e}"))
    }

    fn next_tag(&mut self) -> String {
        self.tag += 1;
        format!("a{:04}", self.tag)
    }

    /// Open a mailbox, unless it is already the open one.
    pub fn select(&mut self, mailbox: &str) -> Result<(), String> {
        if self.selected.as_deref() == Some(mailbox) {
            return Ok(());
        }
        // Cleared first: if the SELECT fails, the previously selected mailbox is no longer open either,
        // and remembering it would make the next call skip a select it needs.
        self.selected = None;
        self.permanent.clear();

        let lines = self
            .command(&format!("SELECT {}", quoted(&encode_mailbox(mailbox))))
            .map_err(|e| format!("cannot open the folder `{mailbox}`: {e}"))?;
        for line in &lines {
            // PERMANENTFLAGS arrives inside the bracketed response code of an untagged OK.
            if line.keyword() == "OK"
                && let Some(Item::Atom(code)) = line.0.get(1)
                && code.to_ascii_uppercase().starts_with("[PERMANENTFLAGS")
            {
                self.permanent = flags_in(code);
            }
        }
        self.selected = Some(mailbox.to_owned());
        Ok(())
    }

    /// The flags the open mailbox will keep. Empty when the server did not say.
    pub fn permanent_flags(&self) -> &[String] {
        &self.permanent
    }

    /// Forget which mailbox is open, so the next [`Session::select`] really selects.
    ///
    /// Needed after anything that changes what is in the mailbox from another connection's point of
    /// view, and after a command that fails part way.
    pub fn forget_selection(&mut self) {
        self.selected = None;
    }

    /// Ask the server whether it is still there. This, not "the socket is open", is what liveness
    /// means: a connection can look fine and be one the server dropped an hour ago.
    pub fn alive(&mut self) -> bool {
        self.command("NOOP").is_ok()
    }
}

/// A `Stream` that stands in for one being upgraded, so the real one can be moved out of the reader.
///
/// It never carries a byte: it is replaced in the same statement that makes it.
fn fake() -> Result<std::net::TcpStream, String> {
    // A socket pair would need libc. A listener on a port the kernel picks, connected to itself, is
    // three lines of std and is closed immediately.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("cannot make a placeholder socket for the TLS upgrade: {e}"))?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    std::net::TcpStream::connect(address).map_err(|e| e.to_string())
}

/// The size of the literal a response line ends with, if it ends with one.
fn literal_size(line: &[u8]) -> Option<usize> {
    let trimmed = trim_end(line);
    if trimmed.last() != Some(&b'}') {
        return None;
    }
    let open = trimmed.iter().rposition(|b| *b == b'{')?;
    let inside = std::str::from_utf8(&trimmed[open + 1..trimmed.len() - 1]).ok()?;
    // `{123+}` is a non-synchronising literal, which a server uses in a response the same way.
    inside.trim_end_matches('+').parse().ok()
}

fn trim_end(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == b'\n' || bytes[end - 1] == b'\r') {
        end -= 1;
    }
    &bytes[..end]
}

/// Strip the bracketed response code a server puts in front of its message, so an error reads as a
/// sentence rather than as `[AUTHENTICATIONFAILED] Authentication failed.`
fn clean(detail: &str) -> String {
    let detail = detail.trim();
    let without = match detail.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map_or(detail, |(_, after)| after),
        None => detail,
    };
    let without = without.trim();
    if without.is_empty() {
        detail.to_owned()
    } else {
        without.to_owned()
    }
}

/// The flags inside a bracketed code such as `[PERMANENTFLAGS (\Seen \Deleted \*)]`.
fn flags_in(code: &str) -> Vec<String> {
    let Some(open) = code.find('(') else {
        return Vec::new();
    };
    let Some(close) = code[open..].find(')') else {
        return Vec::new();
    };
    code[open + 1..open + close]
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// Take a response apart into atoms, strings, literals, and lists.
pub fn parse_items(bytes: &[u8]) -> Vec<Item> {
    let mut at = 0;
    read_items(bytes, &mut at, false)
}

fn read_items(bytes: &[u8], at: &mut usize, nested: bool) -> Vec<Item> {
    let mut items = Vec::new();
    while *at < bytes.len() {
        match bytes[*at] {
            b' ' | b'\r' | b'\n' | b'\t' => *at += 1,
            b'(' => {
                *at += 1;
                items.push(Item::List(read_items(bytes, at, true)));
            }
            b')' => {
                *at += 1;
                if nested {
                    return items;
                }
            }
            b'"' => {
                *at += 1;
                let mut text = Vec::new();
                while *at < bytes.len() && bytes[*at] != b'"' {
                    // Inside a quoted string, a backslash escapes the next byte.
                    if bytes[*at] == b'\\' && *at + 1 < bytes.len() {
                        *at += 1;
                    }
                    text.push(bytes[*at]);
                    *at += 1;
                }
                *at += 1;
                items.push(Item::Text(text));
            }
            b'{' => {
                // A literal: `{123}` then a CRLF, then exactly that many bytes, already read in by
                // `read_logical_line`.
                let Some(close) = bytes[*at..]
                    .iter()
                    .position(|b| *b == b'}')
                    .map(|n| *at + n)
                else {
                    *at = bytes.len();
                    break;
                };
                let size: usize = std::str::from_utf8(&bytes[*at + 1..close])
                    .ok()
                    .and_then(|text| text.trim_end_matches('+').parse().ok())
                    .unwrap_or(0);
                // Exactly one CRLF follows the brace, and the literal's own bytes begin after it. A
                // literal may itself begin with a blank line, such as a header block with none of the
                // fields asked for, and skipping every CR and LF here would eat that and shift every
                // byte that follows.
                let mut from = close + 1;
                if bytes.get(from) == Some(&b'\r') {
                    from += 1;
                }
                if bytes.get(from) == Some(&b'\n') {
                    from += 1;
                }
                let to = (from + size).min(bytes.len());
                items.push(Item::Text(bytes[from..to].to_vec()));
                *at = to;
            }
            _ => {
                let start = *at;
                // An atom runs to a space, a bracket, or a quote - except that `BODY[HEADER.FIELDS
                // (FROM TO)]` is one atom, so a square bracket opens a section that is part of it.
                let mut depth = 0;
                while *at < bytes.len() {
                    match bytes[*at] {
                        b'[' => depth += 1,
                        b']' if depth > 0 => depth -= 1,
                        b' ' | b'(' | b')' | b'\r' | b'\n' if depth == 0 => break,
                        _ => {}
                    }
                    *at += 1;
                }
                let atom = String::from_utf8_lossy(&bytes[start..*at]).into_owned();
                items.push(if atom.eq_ignore_ascii_case("NIL") {
                    Item::Nil
                } else {
                    Item::Atom(atom)
                });
            }
        }
    }
    items
}

/// Quote a string for a command, escaping what IMAP requires.
pub fn quoted(text: &str) -> String {
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Spell a mailbox name the way IMAP does: modified UTF-7, RFC 3501 section 5.1.3.
///
/// This is what makes a German or Norwegian folder name work. `Gelöschte Objekte` on the wire is
/// `Gel&APY-schte Objekte`, and a client that sends the plain UTF-8 gets "no such mailbox".
pub fn encode_mailbox(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut pending: Vec<u16> = Vec::new();

    let flush = |pending: &mut Vec<u16>, out: &mut String| {
        if pending.is_empty() {
            return;
        }
        let bytes: Vec<u8> = pending.iter().flat_map(|unit| unit.to_be_bytes()).collect();
        // The same base64 alphabet with `,` for `/`, and no padding.
        let coded = net::b64::encode(&bytes).replace('/', ",").replace('=', "");
        out.push('&');
        out.push_str(&coded);
        out.push('-');
        pending.clear();
    };

    for c in name.chars() {
        if ('\u{20}'..='\u{7e}').contains(&c) {
            flush(&mut pending, &mut out);
            out.push(c);
            // An ampersand is the escape character, so a literal one is written `&-`.
            if c == '&' {
                out.push('-');
            }
        } else {
            let mut buffer = [0u16; 2];
            pending.extend_from_slice(c.encode_utf16(&mut buffer));
        }
    }
    flush(&mut pending, &mut out);
    out
}

/// The inverse of [`encode_mailbox`].
pub fn decode_mailbox(name: &str) -> String {
    if !name.contains('&') {
        return name.to_owned();
    }
    let mut out = String::with_capacity(name.len());
    let mut rest = name;

    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        match after.find('-') {
            None => {
                // An `&` with no closing `-`. Not valid, so keep it as written.
                out.push('&');
                rest = after;
            }
            Some(0) => {
                out.push('&');
                rest = &after[1..];
            }
            Some(end) => {
                let coded = after[..end].replace(',', "/");
                match net::b64::decode(&coded) {
                    Ok(bytes) => {
                        let units: Vec<u16> = bytes
                            .chunks_exact(2)
                            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                            .collect();
                        out.push_str(&String::from_utf16_lossy(&units));
                    }
                    // Not really an encoded run. Show what arrived rather than dropping the name.
                    Err(_) => out.push_str(&rest[at..=at + end]),
                }
                rest = &after[end + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A set of UIDs written the way IMAP wants: `1,5,9:12`.
///
/// Runs are collapsed because a triage of two hundred messages would otherwise send a command line
/// longer than some servers accept.
pub fn uid_set(uids: &[u32]) -> String {
    let mut sorted: Vec<u32> = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut parts: Vec<String> = Vec::new();
    let mut run: Option<(u32, u32)> = None;
    for uid in sorted {
        run = match run {
            Some((from, to)) if uid == to + 1 => Some((from, uid)),
            Some((from, to)) => {
                parts.push(if from == to {
                    from.to_string()
                } else {
                    format!("{from}:{to}")
                });
                Some((uid, uid))
            }
            None => Some((uid, uid)),
        };
    }
    if let Some((from, to)) = run {
        parts.push(if from == to {
            from.to_string()
        } else {
            format!("{from}:{to}")
        });
    }
    parts.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fetch_response_comes_apart_into_its_pieces() {
        let raw = b" 12 FETCH (UID 345 FLAGS (\\Seen \\Flagged) INTERNALDATE \"21-Aug-2026 14:30:00 +0200\")";
        let line = Line(parse_items(raw));
        assert_eq!(line.keyword(), "FETCH");

        let fields = line.rest()[0].list();
        assert_eq!(fields[0], Item::Atom("UID".to_owned()));
        assert_eq!(fields[1].number(), Some(345));
        assert_eq!(fields[3].list().len(), 2, "two flags");
        assert_eq!(fields[5].text(), "21-Aug-2026 14:30:00 +0200");
    }

    /// A literal's own bytes begin right after the one CRLF that follows the brace. A header block
    /// with none of the fields asked for is the literal `\r\n` itself, and eating it would shift every
    /// byte after it.
    #[test]
    fn a_literal_that_begins_with_a_blank_line_keeps_it() {
        let items = parse_items(b"(BODY[HEADER.FIELDS (X-NONE)] {2}\r\n\r\n UID 7)");
        let fields = items[0].list();
        assert_eq!(fields[1], Item::Text(b"\r\n".to_vec()));
        assert_eq!(fields[2], Item::Atom("UID".to_owned()));
        assert_eq!(fields[3].number(), Some(7));
    }

    /// `BODY[HEADER.FIELDS (FROM TO)]` is one atom, brackets and all. Splitting it at the space inside
    /// the brackets is how a fetch reader loses the field it asked for.
    #[test]
    fn a_bracketed_section_stays_one_atom() {
        let items = parse_items(b"BODY[HEADER.FIELDS (FROM TO)] {5}\r\nhello");
        assert_eq!(
            items[0],
            Item::Atom("BODY[HEADER.FIELDS (FROM TO)]".to_owned())
        );
        assert_eq!(items[1], Item::Text(b"hello".to_vec()));
    }

    #[test]
    fn a_quoted_string_keeps_its_escaped_characters() {
        let items = parse_items(b"\"a \\\"quoted\\\" name\" \"back\\\\slash\"");
        assert_eq!(items[0].text(), "a \"quoted\" name");
        assert_eq!(items[1].text(), "back\\slash");
    }

    #[test]
    fn nil_is_told_from_the_word_nil_in_quotes() {
        let items = parse_items(b"NIL \"NIL\"");
        assert_eq!(items[0], Item::Nil);
        assert_eq!(items[1], Item::Text(b"NIL".to_vec()));
    }

    #[test]
    fn a_literal_is_recognised_only_at_the_end_of_a_line() {
        assert_eq!(literal_size(b"* 1 FETCH (BODY[] {42}\r\n"), Some(42));
        // A non-synchronising literal counts the same in a response.
        assert_eq!(literal_size(b"* 1 FETCH (BODY[] {42+}\r\n"), Some(42));
        // Braces in the middle are ordinary text.
        assert_eq!(
            literal_size(b"* OK [CAPABILITY {not a literal}] ready\r\n"),
            None
        );
        assert_eq!(literal_size(b"* OK ready\r\n"), None);
    }

    /// The names that break a client which sends plain UTF-8.
    #[test]
    fn a_mailbox_name_survives_the_trip_in_both_directions() {
        for (plain, wire) in [
            ("INBOX", "INBOX"),
            ("Gelöschte Objekte", "Gel&APY-schte Objekte"),
            ("Sendt e-post", "Sendt e-post"),
            ("Søppelpost", "S&APg-ppelpost"),
            ("R&D", "R&-D"),
            ("受信箱", "&U9dP4Xux-"),
        ] {
            assert_eq!(encode_mailbox(plain), wire, "encoding {plain}");
            assert_eq!(decode_mailbox(wire), plain, "decoding {wire}");
        }
    }

    /// A name with a `&` that is not an escape, which is what a folder called `Tom & Jerry` looks like
    /// on a server that never encoded it.
    #[test]
    fn a_stray_ampersand_does_not_lose_the_rest_of_the_name() {
        assert_eq!(decode_mailbox("Tom & Jerry"), "Tom & Jerry");
        assert_eq!(decode_mailbox("half&"), "half&");
    }

    #[test]
    fn a_uid_set_collapses_runs() {
        assert_eq!(uid_set(&[1, 2, 3, 7, 9, 10, 11]), "1:3,7,9:11");
        assert_eq!(uid_set(&[5]), "5");
        assert_eq!(uid_set(&[]), "");
        // Out of order and repeated, which is what a list built from search results looks like.
        assert_eq!(uid_set(&[3, 1, 2, 2]), "1:3");
    }

    #[test]
    fn a_response_code_is_stripped_so_the_message_reads_as_a_sentence() {
        assert_eq!(
            clean("[AUTHENTICATIONFAILED] Authentication failed."),
            "Authentication failed."
        );
        assert_eq!(clean("Mailbox does not exist"), "Mailbox does not exist");
        // A code with nothing after it keeps the code, because that is all the server said.
        assert_eq!(clean("[TRYCREATE]"), "[TRYCREATE]");
    }

    #[test]
    fn permanent_flags_are_read_out_of_the_bracketed_code() {
        assert_eq!(
            flags_in("[PERMANENTFLAGS (\\Seen \\Deleted $Junk \\*)]"),
            ["\\Seen", "\\Deleted", "$Junk", "\\*"]
        );
        assert!(flags_in("[READ-WRITE]").is_empty());
    }

    #[test]
    fn quoting_escapes_what_imap_requires() {
        assert_eq!(quoted("plain"), "\"plain\"");
        assert_eq!(quoted("a\"b"), "\"a\\\"b\"");
        assert_eq!(quoted("a\\b"), "\"a\\\\b\"");
    }
}
