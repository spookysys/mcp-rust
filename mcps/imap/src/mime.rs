//! Taking a mail message apart: headers, encodings, character sets, and the tree of MIME parts.
//!
//! A message that arrives as bytes has to survive four separate layers before anything can read it. A
//! header may be folded across lines and may carry non-ASCII text as an encoded word. A body may be
//! base64 or quoted-printable. Its bytes may be in a character set that is not UTF-8. And the whole
//! thing may be a tree of parts, of which two are the same text in different formats and the rest are
//! attachments. Each of those is a separate small job here.
//!
//! Nothing in this file fails. A message whose encoding is wrong, whose character set is misdeclared,
//! or whose boundary never closes is a message you still want to read, so every step falls back to
//! something legible rather than refusing. Spam is often malformed on purpose, and a reader that
//! refused malformed mail would refuse exactly the mail you most want to look at.

use net::b64;

/// The headers of a message or a part, in the order they arrived, with names lowercased.
#[derive(Debug, Default, Clone)]
pub struct Headers(Vec<(String, String)>);

impl Headers {
    /// The first value of a header, exactly as it arrived.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// The first value of a header, with any encoded words turned back into text. What a person reads.
    pub fn text(&self, name: &str) -> Option<String> {
        self.get(name).map(decode_words)
    }

    /// Every header, for the tools that show them raw.
    pub fn each(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
    }
}

/// One MIME part: what it is, what it is called, and either its bytes or its children.
#[derive(Debug, Default, Clone)]
pub struct Part {
    /// Lowercase, such as `text/plain`. `text/plain` when the part declared nothing, which is what
    /// RFC 2045 says the absence means.
    pub mime: String,
    pub charset: Option<String>,
    /// `inline` or `attachment`, lowercased, when the part said.
    pub disposition: Option<String>,
    /// The name to save it under, from `Content-Disposition` or from the content type.
    pub filename: Option<String>,
    /// The `Content-ID` an HTML body refers to as `cid:...`, with the angle brackets removed.
    pub content_id: Option<String>,
    /// The decoded bytes. Empty for a part that has children.
    pub body: Vec<u8>,
    pub children: Vec<Part>,
}

impl Part {
    /// The body as text, decoded from whatever character set it declared.
    pub fn text(&self) -> String {
        decode_charset(&self.body, self.charset.as_deref())
    }

    /// Whether this part is something to save rather than something to read.
    ///
    /// A part is an attachment when it says so, or when it has a filename and is not the message text.
    /// An inline image with a `Content-ID` is not one: it belongs to the HTML body and listing it
    /// beside the real attachments makes a two-line mail with a signature logo look like it carries a
    /// file.
    pub fn is_attachment(&self) -> bool {
        if self.disposition.as_deref() == Some("attachment") {
            return true;
        }
        if self.content_id.is_some() && self.mime.starts_with("image/") {
            return false;
        }
        self.filename.is_some()
    }

    /// This part and every part below it.
    pub fn walk<'a>(&'a self, found: &mut Vec<&'a Part>) {
        found.push(self);
        for child in &self.children {
            child.walk(found);
        }
    }
}

/// A whole message: its headers, and the tree below them.
#[derive(Debug, Default, Clone)]
pub struct Message {
    pub headers: Headers,
    pub root: Part,
}

impl Message {
    /// Every part in the message, the top one first.
    pub fn parts(&self) -> Vec<&Part> {
        let mut found = Vec::new();
        self.root.walk(&mut found);
        found
    }

    /// The plain text of the message, if it has any.
    ///
    /// `multipart/alternative` lists the formats worst-first, so the last `text/plain` is the best one.
    pub fn plain(&self) -> Option<String> {
        self.parts()
            .iter()
            .rev()
            .find(|part| part.mime == "text/plain" && !part.is_attachment())
            .map(|part| part.text())
    }

    /// The HTML of the message, if it has any.
    pub fn html(&self) -> Option<String> {
        self.parts()
            .iter()
            .rev()
            .find(|part| part.mime == "text/html" && !part.is_attachment())
            .map(|part| part.text())
    }

    /// The parts a person would call attachments.
    pub fn attachments(&self) -> Vec<&Part> {
        self.parts()
            .into_iter()
            .filter(|part| part.is_attachment())
            .collect()
    }
}

/// Read a whole message.
pub fn parse(raw: &[u8]) -> Message {
    let (headers, body) = split_headers(raw);
    let root = part(&headers, body);
    Message { headers, root }
}

/// Split the header block from the body at the first blank line.
///
/// A message with no blank line at all is all headers and no body, which is what a `HEADER` fetch
/// returns, so that case must not lose the headers.
fn split_headers(raw: &[u8]) -> (Headers, &[u8]) {
    let mut at = 0;
    while at < raw.len() {
        let line_end = raw[at..].iter().position(|b| *b == b'\n').map(|n| at + n);
        let Some(end) = line_end else { break };
        let line = &raw[at..end];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            return (read_headers(&raw[..at]), &raw[end + 1..]);
        }
        at = end + 1;
    }
    (read_headers(raw), &[])
}

/// Read a header block, joining folded lines.
fn read_headers(block: &[u8]) -> Headers {
    // Headers are ASCII by specification. Any byte that is not is a sender ignoring that, and reading
    // it lossily keeps the rest of the header rather than dropping the whole message.
    let text = String::from_utf8_lossy(block);
    let mut headers: Vec<(String, String)> = Vec::new();

    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with([' ', '\t']) {
            // A continuation. The fold is replaced by a single space, which is what RFC 5322 says an
            // unfolded header means, and it keeps a long subject from running two words together.
            if let Some((_, value)) = headers.last_mut() {
                value.push(' ');
                value.push_str(line.trim_start());
            }
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    Headers(headers)
}

/// Build one part from its headers and its raw body, recursing into a multipart.
fn part(headers: &Headers, body: &[u8]) -> Part {
    let content_type = headers.get("content-type").unwrap_or("text/plain");
    let (mime, params) = split_params(content_type);
    let mime = mime.trim().to_ascii_lowercase();

    let disposition_header = headers.get("content-disposition").unwrap_or("");
    let (disposition, disposition_params) = split_params(disposition_header);
    let disposition = Some(disposition.trim().to_ascii_lowercase()).filter(|d| !d.is_empty());

    // A filename may be on either header, and RFC 2183 prefers the one on the disposition.
    let filename = param(&disposition_params, "filename")
        .or_else(|| param(&params, "name"))
        .map(|name| decode_words(&name));

    let mut built = Part {
        charset: param(&params, "charset").map(|set| set.to_ascii_lowercase()),
        disposition,
        filename,
        content_id: headers.get("content-id").map(|id| {
            id.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        }),
        ..Part::default()
    };

    if let Some(boundary) = param(&params, "boundary").filter(|_| mime.starts_with("multipart/")) {
        built.children = pieces(body, &boundary)
            .into_iter()
            .map(|piece| {
                let (child_headers, child_body) = split_headers(piece);
                part(&child_headers, child_body)
            })
            .collect();
    } else {
        built.body = decode_transfer(body, headers.get("content-transfer-encoding"));
    }

    built.mime = mime;
    built
}

/// Cut a multipart body at its boundaries.
///
/// The preamble before the first boundary and the epilogue after the closing one are dropped, as they
/// should be: the preamble is usually "This is a multi-part message in MIME format." A body whose
/// closing boundary never arrives still yields the parts before the truncation, because half a mail is
/// better than none.
fn pieces<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    let opening = format!("--{boundary}");
    let mut found = Vec::new();
    let mut start: Option<usize> = None;
    let mut at = 0;

    while at < body.len() {
        let end = body[at..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(body.len(), |n| at + n + 1);
        let line = &body[at..end];
        let trimmed = trim_end(line);

        if trimmed.starts_with(opening.as_bytes()) {
            if let Some(from) = start {
                // The CRLF before a boundary belongs to the boundary, not to the part before it.
                found.push(trim_end(&body[from..at]));
            }
            // `--boundary--` closes the multipart; anything after it is the epilogue.
            if trimmed.len() >= opening.len() + 2
                && &trimmed[opening.len()..opening.len() + 2] == b"--"
            {
                return found;
            }
            start = Some(end);
        }
        at = end;
    }

    if let Some(from) = start {
        found.push(trim_end(&body[from..]));
    }
    found
}

fn trim_end(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == b'\n' || bytes[end - 1] == b'\r') {
        end -= 1;
    }
    &bytes[..end]
}

/// Undo `Content-Transfer-Encoding`.
fn decode_transfer(body: &[u8], encoding: Option<&str>) -> Vec<u8> {
    match encoding.map(|e| e.trim().to_ascii_lowercase()).as_deref() {
        Some("base64") => {
            // A body that will not decode is kept as it arrived. Some senders label 8-bit text as
            // base64, and showing the text beats showing nothing.
            b64::decode(&String::from_utf8_lossy(body)).unwrap_or_else(|_| body.to_vec())
        }
        Some("quoted-printable") => decode_quoted_printable(body),
        _ => body.to_vec(),
    }
}

/// Undo quoted-printable, RFC 2045 section 6.7.
pub fn decode_quoted_printable(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let mut at = 0;
    while at < body.len() {
        if body[at] != b'=' {
            out.push(body[at]);
            at += 1;
            continue;
        }
        // `=` at the end of a line is a soft break: the line continues, and neither the `=` nor the
        // line ending is part of the text.
        let rest = &body[at + 1..];
        if rest.first() == Some(&b'\n') {
            at += 2;
        } else if rest.starts_with(b"\r\n") {
            at += 3;
        } else if rest.len() >= 2
            && let Some(byte) = hex(rest[0]).zip(hex(rest[1])).map(|(hi, lo)| hi * 16 + lo)
        {
            out.push(byte);
            at += 3;
        } else {
            // An `=` that is not an escape. Senders do this, and dropping it would change the text.
            out.push(b'=');
            at += 1;
        }
    }
    out
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Turn bytes into text, following the declared character set.
///
/// Five sets are handled exactly, and they cover essentially all mail: UTF-8, US-ASCII, the two Latin
/// alphabets, and the Windows set that a great deal of mail declares as Latin-1 but is not. Anything
/// else is read as UTF-8 with the bad bytes replaced, which keeps the ASCII skeleton of the text
/// readable even when the accents are lost.
pub fn decode_charset(bytes: &[u8], charset: Option<&str>) -> String {
    let set = charset.unwrap_or("utf-8").trim().to_ascii_lowercase();
    let set = set.trim_matches('"');
    match set {
        "utf-8" | "utf8" | "us-ascii" | "ascii" | "" => String::from_utf8_lossy(bytes).into_owned(),
        "iso-8859-1" | "latin1" | "iso8859-1" => bytes.iter().map(|b| char::from(*b)).collect(),
        "windows-1252" | "cp1252" => bytes.iter().map(|b| cp1252(*b)).collect(),
        "iso-8859-15" | "latin9" => bytes.iter().map(|b| latin9(*b)).collect(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Windows-1252 differs from Latin-1 only in the 32 positions Latin-1 leaves as control codes. Those
/// are where the curly quotes and the dashes live, which is why so much mail needs this.
fn cp1252(byte: u8) -> char {
    const HIGH: [char; 32] = [
        '\u{20ac}', '\u{81}', '\u{201a}', '\u{192}', '\u{201e}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{2c6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8d}', '\u{17d}',
        '\u{8f}', '\u{90}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}',
        '\u{2014}', '\u{2dc}', '\u{2122}', '\u{161}', '\u{203a}', '\u{153}', '\u{9d}', '\u{17e}',
        '\u{178}',
    ];
    match byte {
        0x80..=0x9f => HIGH[(byte - 0x80) as usize],
        _ => char::from(byte),
    }
}

/// Latin-9 is Latin-1 with eight positions changed, the euro sign among them.
fn latin9(byte: u8) -> char {
    match byte {
        0xa4 => '\u{20ac}',
        0xa6 => '\u{160}',
        0xa8 => '\u{161}',
        0xb4 => '\u{17d}',
        0xb8 => '\u{17e}',
        0xbc => '\u{152}',
        0xbd => '\u{153}',
        0xbe => '\u{178}',
        _ => char::from(byte),
    }
}

/// Turn the encoded words in a header back into text, RFC 2047.
///
/// An encoded word looks like `=?UTF-8?B?SGFsbG8=?=`. Two of them in a row with only whitespace
/// between are joined without the whitespace, because a long subject is split mid-word and rejoining
/// with a space would insert one that was never there.
pub fn decode_words(header: &str) -> String {
    if !header.contains("=?") {
        return header.to_owned();
    }
    let mut out = String::with_capacity(header.len());
    let mut rest = header;
    // Whether the previous thing written was an encoded word, so the whitespace after it can be
    // dropped if another one follows.
    let mut after_word = false;

    while let Some(start) = rest.find("=?") {
        let (before, from) = rest.split_at(start);
        // Whitespace between two encoded words is separator, not text.
        if !(after_word && before.trim().is_empty() && !before.is_empty()) {
            out.push_str(before);
        }

        match encoded_word(from) {
            Some((text, used)) => {
                out.push_str(&text);
                rest = &from[used..];
                after_word = true;
            }
            None => {
                // Not an encoded word after all, just text that starts with `=?`.
                out.push_str("=?");
                rest = &from[2..];
                after_word = false;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Read one `=?charset?encoding?text?=`, returning the text and how many bytes it took.
fn encoded_word(from: &str) -> Option<(String, usize)> {
    let body = from.strip_prefix("=?")?;
    // The closing `?=` is looked for after the charset and the encoding, not from the start: a Q text
    // that begins with an escaped byte, `=?UTF-8?q?=C3=9C...`, puts a `?=` right after the `q`.
    let (charset, rest) = body.split_once('?')?;
    let (encoding, rest) = rest.split_once('?')?;
    let end = rest.find("?=")?;
    let text = &rest[..end];
    if charset.is_empty() || text.contains(' ') {
        // A space inside means this was not one word: RFC 2047 forbids it, and reading on would
        // swallow the rest of the header.
        return None;
    }
    let used = 2 + charset.len() + 1 + encoding.len() + 1 + end + 2;

    let bytes = match encoding.to_ascii_lowercase().as_str() {
        "b" => b64::decode(text).ok()?,
        // The Q encoding is quoted-printable with one change: an underscore is a space.
        "q" => decode_quoted_printable(text.replace('_', " ").as_bytes()),
        _ => return None,
    };
    Some((decode_charset(&bytes, Some(charset)), used))
}

/// Split a header value into its first token and its parameters: `text/plain; charset=utf-8`.
fn split_params(value: &str) -> (String, Vec<(String, String)>) {
    let mut parts = value.split(';');
    let first = parts.next().unwrap_or("").to_owned();
    let params = parts
        .filter_map(|part| {
            let (key, value) = part.split_once('=')?;
            Some((
                key.trim().to_ascii_lowercase(),
                value.trim().trim_matches('"').to_owned(),
            ))
        })
        .collect();
    (first, params)
}

/// One parameter, handling the two ways RFC 2231 spells a long or non-ASCII one.
///
/// `filename*=UTF-8''a%20b` carries its own character set. `filename*0=`, `filename*1=` split a long
/// value across lines, and the two can be combined as `filename*0*=`.
fn param(params: &[(String, String)], name: &str) -> Option<String> {
    if let Some((_, value)) = params.iter().find(|(key, _)| key == name) {
        return Some(value.clone());
    }
    // The extended single-value form.
    if let Some((_, value)) = params.iter().find(|(key, _)| key == &format!("{name}*")) {
        return Some(extended(value));
    }
    // The continuation form: gather the numbered pieces in order.
    let mut pieces: Vec<(usize, &str, bool)> = params
        .iter()
        .filter_map(|(key, value)| {
            let rest = key.strip_prefix(name)?.strip_prefix('*')?;
            let (number, encoded) = match rest.strip_suffix('*') {
                Some(number) => (number, true),
                None => (rest, false),
            };
            Some((number.parse().ok()?, value.as_str(), encoded))
        })
        .collect();
    if pieces.is_empty() {
        return None;
    }
    pieces.sort_by_key(|(number, _, _)| *number);

    let joined: String = pieces
        .iter()
        .map(|(_, value, encoded)| {
            if *encoded {
                extended(value)
            } else {
                (*value).to_owned()
            }
        })
        .collect();
    Some(joined)
}

/// Read `UTF-8''a%20b`, or just `a%20b` when the character set was on an earlier piece.
fn extended(value: &str) -> String {
    let mut fields = value.splitn(3, '\'');
    let (charset, text) = match (fields.next(), fields.next(), fields.next()) {
        (Some(charset), Some(_language), Some(text)) => (Some(charset), text),
        _ => (None, value),
    };

    let mut bytes = Vec::with_capacity(text.len());
    let raw = text.as_bytes();
    let mut at = 0;
    while at < raw.len() {
        if raw[at] == b'%'
            && at + 2 < raw.len()
            && let Some(byte) = hex(raw[at + 1])
                .zip(hex(raw[at + 2]))
                .map(|(hi, lo)| hi * 16 + lo)
        {
            bytes.push(byte);
            at += 3;
        } else {
            bytes.push(raw[at]);
            at += 1;
        }
    }
    decode_charset(&bytes, charset)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Q text may begin with an escaped byte, which puts a `?=` right after the encoding letter. The
    /// close of the word is the `?=` after the text, not the first one in sight.
    #[test]
    fn a_q_word_that_begins_with_an_escaped_byte_is_decoded() {
        assert_eq!(
            decode_words("=?UTF-8?q?=C3=9Cbungswochenende,_Vortr=C3=A4ge_&_neue_Impulse?="),
            "Übungswochenende, Vorträge & neue Impulse"
        );
    }

    #[test]
    fn a_folded_header_joins_into_one_line() {
        let message =
            parse(b"Subject: a long subject\r\n that was folded\r\nFrom: a@b.c\r\n\r\nbody\r\n");
        assert_eq!(
            message.headers.get("subject"),
            Some("a long subject that was folded")
        );
        assert_eq!(message.headers.get("from"), Some("a@b.c"));
        assert_eq!(message.plain().as_deref(), Some("body\r\n"));
    }

    /// A subject in German, split into two encoded words the way a mail client splits a long one.
    #[test]
    fn encoded_words_decode_and_two_in_a_row_join_without_a_space() {
        assert_eq!(decode_words("=?UTF-8?B?SGFsbG8gV2VsdA==?="), "Hallo Welt");
        assert_eq!(decode_words("=?utf-8?q?Gr=C3=BC=C3=9Fe?="), "Grüße");
        // The underscore is a space in the Q encoding, which is the difference from quoted-printable.
        assert_eq!(decode_words("=?utf-8?q?a_b?="), "a b");
        // Split mid-word: the whitespace between the two is a separator, not text.
        assert_eq!(
            decode_words("=?utf-8?q?Rechnungs?= =?utf-8?q?nummer?="),
            "Rechnungsnummer"
        );
        // Text either side is kept, and so is the space between text and a word.
        assert_eq!(
            decode_words("Re: =?utf-8?B?SGFsbG8=?= (fwd)"),
            "Re: Hallo (fwd)"
        );
    }

    #[test]
    fn something_that_only_looks_like_an_encoded_word_is_left_alone() {
        assert_eq!(decode_words("what =? this"), "what =? this");
        assert_eq!(
            decode_words("=?utf-8?x?unknown encoding?="),
            "=?utf-8?x?unknown encoding?="
        );
        assert_eq!(decode_words("no words here"), "no words here");
    }

    #[test]
    fn quoted_printable_undoes_escapes_and_soft_line_breaks() {
        assert_eq!(
            decode_quoted_printable(b"Gr=C3=BC=C3=9Fe"),
            "Grüße".as_bytes()
        );
        assert_eq!(decode_quoted_printable(b"one=\r\ntwo"), b"onetwo");
        assert_eq!(decode_quoted_printable(b"one=\ntwo"), b"onetwo");
        // An `=` that escapes nothing is kept, because senders write them.
        assert_eq!(decode_quoted_printable(b"a=b"), b"a=b");
        assert_eq!(decode_quoted_printable(b"100% = fine"), b"100% = fine");
    }

    /// The character sets that most mail actually uses, including the one a great deal of mail
    /// mislabels.
    #[test]
    fn the_common_character_sets_decode() {
        assert_eq!(decode_charset("Grüße".as_bytes(), Some("utf-8")), "Grüße");
        assert_eq!(
            decode_charset(&[0x47, 0x72, 0xfc, 0xdf, 0x65], Some("iso-8859-1")),
            "Grüße"
        );
        // 0x93 and 0x94 are curly quotes in Windows-1252 and control codes in Latin-1.
        assert_eq!(
            decode_charset(&[0x93, 0x61, 0x94], Some("windows-1252")),
            "\u{201c}a\u{201d}"
        );
        assert_eq!(decode_charset(&[0xa4], Some("iso-8859-15")), "€");
        // An unknown set keeps the ASCII skeleton rather than refusing.
        assert_eq!(
            decode_charset(b"plain ascii", Some("koi8-r")),
            "plain ascii"
        );
    }

    const NEWSLETTER: &[u8] = b"From: Shop <shop@example.org>\r\n\
Subject: =?utf-8?q?Ihre_Bestellung?=\r\n\
Content-Type: multipart/mixed; boundary=\"OUTER\"\r\n\
\r\n\
This is a multi-part message in MIME format.\r\n\
--OUTER\r\n\
Content-Type: multipart/alternative; boundary=\"INNER\"\r\n\
\r\n\
--INNER\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
Content-Transfer-Encoding: quoted-printable\r\n\
\r\n\
Gr=C3=BC=C3=9Fe aus dem Shop\r\n\
--INNER\r\n\
Content-Type: text/html; charset=utf-8\r\n\
\r\n\
<p>Gr&uuml;&szlig;e</p>\r\n\
--INNER--\r\n\
--OUTER\r\n\
Content-Type: application/pdf; name=\"rechnung.pdf\"\r\n\
Content-Disposition: attachment; filename=\"rechnung.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
JVBERi0xLjQK\r\n\
--OUTER\r\n\
Content-Type: image/png\r\n\
Content-ID: <logo@shop>\r\n\
Content-Disposition: inline\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
iVBORw0K\r\n\
--OUTER--\r\n\
an epilogue nobody reads\r\n";

    #[test]
    fn a_real_newsletter_comes_apart_into_its_text_html_and_one_attachment() {
        let message = parse(NEWSLETTER);
        assert_eq!(
            message.headers.text("subject").as_deref(),
            Some("Ihre Bestellung")
        );
        assert_eq!(message.plain().as_deref(), Some("Grüße aus dem Shop"));
        assert_eq!(message.html().as_deref(), Some("<p>Gr&uuml;&szlig;e</p>"));

        // The preamble and the epilogue are not parts, and the inline logo is not an attachment.
        let attachments = message.attachments();
        assert_eq!(attachments.len(), 1, "only the PDF is an attachment");
        assert_eq!(attachments[0].filename.as_deref(), Some("rechnung.pdf"));
        assert_eq!(attachments[0].body, b"%PDF-1.4\n");

        // The logo is still in the tree, so an HTML body referring to `cid:logo@shop` can find it.
        let logo = message
            .parts()
            .into_iter()
            .find(|part| part.content_id.as_deref() == Some("logo@shop"))
            .expect("the logo");
        assert_eq!(logo.mime, "image/png");
    }

    /// A truncated multipart. Losing the whole message over a missing closing boundary would lose
    /// exactly the mail worth looking at.
    #[test]
    fn a_multipart_that_never_closes_still_yields_what_arrived() {
        let truncated = b"Content-Type: multipart/mixed; boundary=\"B\"\r\n\r\n\
--B\r\nContent-Type: text/plain\r\n\r\nthe part that arrived\r\n";
        let message = parse(truncated);
        assert_eq!(message.plain().as_deref(), Some("the part that arrived"));
    }

    /// A filename with a space and an umlaut, in the two shapes RFC 2231 allows.
    #[test]
    fn an_awkward_filename_reads_in_both_of_its_forms() {
        let extended_form = parse(
            b"Content-Type: application/pdf\r\n\
              Content-Disposition: attachment; filename*=UTF-8''Gr%C3%BC%C3%9Fe%20alt.pdf\r\n\r\nx",
        );
        assert_eq!(
            extended_form.root.filename.as_deref(),
            Some("Grüße alt.pdf")
        );

        let continued = parse(
            b"Content-Type: application/pdf\r\n\
              Content-Disposition: attachment; filename*0*=UTF-8''Gr%C3%BC; filename*1*=%C3%9Fe.pdf\r\n\r\nx",
        );
        assert_eq!(continued.root.filename.as_deref(), Some("Grüße.pdf"));

        let encoded_word = parse(
            b"Content-Type: application/pdf; name=\"=?utf-8?q?Gr=C3=BC=C3=9Fe.pdf?=\"\r\n\r\nx",
        );
        assert_eq!(encoded_word.root.filename.as_deref(), Some("Grüße.pdf"));
    }

    /// A message with no MIME headers at all, which is what a plain reply from an old client is.
    #[test]
    fn a_message_with_no_mime_headers_is_plain_text() {
        let message = parse(b"From: a@b.c\r\nSubject: hi\r\n\r\njust text\r\n");
        assert_eq!(message.root.mime, "text/plain");
        assert_eq!(message.plain().as_deref(), Some("just text\r\n"));
        assert!(message.attachments().is_empty());
    }

    /// A header fetch has no body at all, and must still give up its headers.
    #[test]
    fn headers_with_no_body_still_parse() {
        let message = parse(b"From: a@b.c\r\nSubject: hi\r\n");
        assert_eq!(message.headers.get("subject"), Some("hi"));
    }

    /// A body labelled base64 that is not. Showing the text beats showing nothing.
    #[test]
    fn a_body_that_lies_about_its_encoding_is_shown_as_it_arrived() {
        let message = parse(
            b"Content-Type: text/plain\r\nContent-Transfer-Encoding: base64\r\n\r\nnot base64 at all!\r\n",
        );
        assert_eq!(message.plain().as_deref(), Some("not base64 at all!\r\n"));
    }

    /// `multipart/alternative` lists worst first, so the last text part is the one to show.
    #[test]
    fn the_best_alternative_is_the_last_one() {
        let message = parse(
            b"Content-Type: multipart/alternative; boundary=B\r\n\r\n\
--B\r\nContent-Type: text/plain\r\n\r\nfirst\r\n\
--B\r\nContent-Type: text/plain\r\n\r\nsecond\r\n--B--\r\n",
        );
        assert_eq!(message.plain().as_deref(), Some("second"));
    }
}
