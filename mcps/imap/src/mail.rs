//! What this backend actually asks a mail server for: folders, searches, messages, flags, and moves.
//!
//! [`crate::imap`] handles the protocol - tags, literals, parsing. This is the layer above it, where a
//! command has a name a person would use. Nothing here holds state between calls, and nothing keeps a
//! copy of a message: a search is a `SEARCH` on the server and reading a message is a `FETCH`, every
//! time.
//!
//! Two things are worth knowing before reading on. Everything addresses messages by UID rather than by
//! sequence number, because a sequence number changes when anything else in the folder is deleted and
//! a UID does not. And a folder's role - which one is Sent, which is Drafts - comes from the flags
//! RFC 6154 defines rather than from its name, because the name is in the account owner's language.

use net::Stamp;
use net::date::{Date, parse_internaldate};

use crate::imap::{Item, Line, Piece, Session, decode_mailbox, encode_mailbox, quoted, uid_set};
use crate::mime;

/// One folder on the server.
#[derive(Debug, Clone)]
pub struct Folder {
    pub name: String,
    /// What separates the levels of a path, such as `/` or `.`. `None` for a flat namespace. It is
    /// what tells a caller whether a subfolder is `Archive/2026` or `Archive.2026`.
    pub delimiter: Option<char>,
    /// `\Sent`, `\Drafts`, `\Trash`, `\Junk`, `\Archive`, or `\All`, when the server says.
    pub special_use: Option<String>,
    /// False for a folder that only holds other folders and cannot be opened.
    pub selectable: bool,
}

/// What `STATUS` says about a folder.
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub messages: u32,
    pub unseen: u32,
    pub recent: u32,
    pub uid_next: u32,
    pub uid_validity: u32,
}

/// The headers of one message, which is what a listing shows.
#[derive(Debug, Clone)]
pub struct Summary {
    pub uid: u32,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub date: Option<Stamp>,
    pub message_id: Option<String>,
    pub flags: Vec<String>,
    pub size: u32,
}

impl Summary {
    /// The flags that are not the server's own, which is where a colour label or a client's own tag
    /// lives. A system flag begins with a backslash.
    pub fn keywords(&self) -> Vec<&str> {
        self.flags
            .iter()
            .filter(|flag| !flag.starts_with('\\'))
            .map(String::as_str)
            .collect()
    }

    /// Whether the message has been read.
    pub fn seen(&self) -> bool {
        self.flags
            .iter()
            .any(|flag| flag.eq_ignore_ascii_case("\\Seen"))
    }
}

/// What to search for. Every field left out is a term not sent, and a search with no terms at all is
/// `ALL`.
#[derive(Debug, Clone, Default)]
pub struct Criteria {
    pub from: Option<String>,
    pub to: Option<String>,
    pub subject: Option<String>,
    pub body: Option<String>,
    /// Days, because IMAP SEARCH compares dates and nothing finer. `since` includes the day, and
    /// `before` excludes it.
    pub since: Option<Date>,
    pub before: Option<Date>,
    pub seen: Option<bool>,
    pub flagged: Option<bool>,
    pub keywords: Vec<String>,
    pub un_keywords: Vec<String>,
    /// A header and the text to look for in it, such as `("message-id", "<abc@x>")`.
    pub header: Option<(String, String)>,
}

/// One term of a search: a word IMAP knows, or text from the caller.
enum Term {
    Word(String),
    Text(String),
}

impl Criteria {
    /// The text terms, with the blank ones left out. `FROM ""` matches every message, which is never
    /// what a caller meant and is exactly what a delete must not do.
    fn texts(&self) -> impl Iterator<Item = (&'static str, &str)> {
        [
            ("FROM", &self.from),
            ("TO", &self.to),
            ("SUBJECT", &self.subject),
            ("BODY", &self.body),
        ]
        .into_iter()
        .filter_map(|(word, value)| {
            let value = value.as_deref()?.trim();
            (!value.is_empty()).then_some((word, value))
        })
    }

    /// Whether this searches for anything at all. A search with no terms would match the whole folder,
    /// which is a thing to refuse before deleting rather than after.
    pub fn is_empty(&self) -> bool {
        self.texts().next().is_none()
            && self.since.is_none()
            && self.before.is_none()
            && self.seen.is_none()
            && self.flagged.is_none()
            && self.keywords.is_empty()
            && self.un_keywords.is_empty()
            && self.header.is_none()
    }

    fn terms(&self) -> Vec<Term> {
        let mut terms = Vec::new();
        for (word, value) in self.texts() {
            terms.push(Term::Word(word.to_owned()));
            terms.push(Term::Text(value.to_owned()));
        }

        if let Some(since) = self.since {
            terms.push(Term::Word(format!("SINCE {}", since.imap())));
        }
        if let Some(before) = self.before {
            terms.push(Term::Word(format!("BEFORE {}", before.imap())));
        }
        if let Some(seen) = self.seen {
            terms.push(Term::Word(if seen { "SEEN" } else { "UNSEEN" }.to_owned()));
        }
        if let Some(flagged) = self.flagged {
            terms.push(Term::Word(
                if flagged { "FLAGGED" } else { "UNFLAGGED" }.to_owned(),
            ));
        }
        if let Some((name, value)) = &self.header {
            terms.push(Term::Word(format!("HEADER {}", quoted(name))));
            terms.push(Term::Text(value.clone()));
        }

        // IMAP search is an AND of its terms, so several keywords have to be ORed by hand. `OR` is
        // binary, so three keywords are `OR a OR b c`.
        if !self.keywords.is_empty() {
            for _ in 1..self.keywords.len() {
                terms.push(Term::Word("OR".to_owned()));
            }
            for keyword in &self.keywords {
                terms.push(Term::Word(format!("KEYWORD {keyword}")));
            }
        }
        // Excluding several is the same OR, negated once: having none of them is not having any.
        if !self.un_keywords.is_empty() {
            terms.push(Term::Word("NOT".to_owned()));
            terms.push(Term::Word("(".to_owned()));
            for _ in 1..self.un_keywords.len() {
                terms.push(Term::Word("OR".to_owned()));
            }
            for keyword in &self.un_keywords {
                terms.push(Term::Word(format!("KEYWORD {keyword}")));
            }
            terms.push(Term::Word(")".to_owned()));
        }

        if terms.is_empty() {
            terms.push(Term::Word("ALL".to_owned()));
        }
        terms
    }
}

/// Every folder on the server.
pub fn folders(session: &mut Session) -> Result<Vec<Folder>, String> {
    // `LIST "" "*"` is every folder in every namespace. The special-use flags come back as ordinary
    // mailbox attributes on any server that has them, so nothing extra is asked for.
    let lines = session.command("LIST \"\" \"*\"")?;
    Ok(lines
        .iter()
        .filter(|line| line.keyword() == "LIST")
        .filter_map(folder_from)
        .collect())
}

fn folder_from(line: &Line) -> Option<Folder> {
    let fields = line.rest();
    let attributes: Vec<String> = fields.first()?.list().iter().map(Item::text).collect();
    let delimiter = fields.get(1).map(Item::text).and_then(|d| d.chars().next());
    let name = decode_mailbox(&fields.get(2)?.text());

    let special_use = attributes
        .iter()
        .find(|attribute| {
            matches!(
                attribute.to_ascii_lowercase().as_str(),
                "\\sent" | "\\drafts" | "\\trash" | "\\junk" | "\\archive" | "\\all" | "\\flagged"
            )
        })
        .cloned();
    let selectable = !attributes
        .iter()
        .any(|attribute| attribute.eq_ignore_ascii_case("\\Noselect"));

    Some(Folder {
        name,
        delimiter,
        special_use,
        selectable,
    })
}

/// The folder with a given role, by its RFC 6154 flag first and by name only as a fallback.
///
/// The flag is language-independent, which is the whole reason to prefer it: the Sent folder is
/// `Gesendet` on one account and `Sendt e-post` on another, and both carry `\Sent`.
pub fn by_role<'a>(folders: &'a [Folder], role: &str, names: &[&str]) -> Option<&'a Folder> {
    folders
        .iter()
        .find(|folder| {
            folder
                .special_use
                .as_deref()
                .is_some_and(|use_| use_.eq_ignore_ascii_case(role))
        })
        .or_else(|| {
            folders.iter().find(|folder| {
                names
                    .iter()
                    .any(|name| folder.name.eq_ignore_ascii_case(name))
            })
        })
}

/// The names a Sent folder goes by on servers that do not advertise `\Sent`.
pub const SENT_NAMES: &[&str] = &[
    "Sent",
    "Sent Items",
    "Sent Messages",
    "Sent Mail",
    "INBOX.Sent",
    "[Gmail]/Sent Mail",
    "Gesendet",
    "Gesendete Elemente",
    "Gesendete Objekte",
    "Sendt e-post",
    "Sendte elementer",
    "Éléments envoyés",
    "Messages envoyés",
    "Enviados",
    "Inviati",
    "Verzonden",
];

/// The names a Drafts folder goes by on servers that do not advertise `\Drafts`.
pub const DRAFT_NAMES: &[&str] = &[
    "Drafts",
    "Draft",
    "INBOX.Drafts",
    "[Gmail]/Drafts",
    "Entwürfe",
    "Kladd",
    "Kladder",
    "Brouillons",
    "Borradores",
    "Bozze",
    "Concepten",
];

/// The names a Trash folder goes by on servers that do not advertise `\Trash`. Outlook's "Deleted
/// Items" starts with `Deleted`.
pub const TRASH_NAMES: &[&str] = &[
    "Trash",
    "Deleted",
    "Papierkorb",
    "Gelöschte Objekte",
    "Kurv",
    "Bin",
];

/// The trash folder's name, when the account has one. Every delete asks this, so the same folder is
/// found whether one message goes or five hundred.
pub fn trash(session: &mut Session) -> Result<Option<String>, String> {
    Ok(by_role(&folders(session)?, "\\Trash", TRASH_NAMES).map(|folder| folder.name.clone()))
}

/// What `STATUS` says about a folder, without opening it.
pub fn status(session: &mut Session, folder: &str) -> Result<Status, String> {
    let lines = session.command(&format!(
        "STATUS {} (MESSAGES RECENT UNSEEN UIDNEXT UIDVALIDITY)",
        quoted(&encode_mailbox(folder))
    ))?;

    let mut status = Status::default();
    for line in lines.iter().filter(|line| line.keyword() == "STATUS") {
        // `* STATUS "INBOX" (MESSAGES 42 UNSEEN 3 ...)`: the counts are a flat list of name and value.
        let Some(fields) = line
            .rest()
            .iter()
            .find(|item| matches!(item, Item::List(_)))
        else {
            continue;
        };
        for pair in fields.list().chunks(2) {
            let [name, value] = pair else { continue };
            let Some(number) = value.number() else {
                continue;
            };
            match name.text().to_ascii_uppercase().as_str() {
                "MESSAGES" => status.messages = number,
                "UNSEEN" => status.unseen = number,
                "RECENT" => status.recent = number,
                "UIDNEXT" => status.uid_next = number,
                "UIDVALIDITY" => status.uid_validity = number,
                _ => {}
            }
        }
    }
    Ok(status)
}

/// The UIDs in a folder that match, newest last (which is the order the server returns).
pub fn search(
    session: &mut Session,
    folder: &str,
    criteria: &Criteria,
) -> Result<Vec<u32>, String> {
    session.select(folder)?;
    let terms = criteria.terms();

    // Any term with a byte over 127 has to go as a literal under a declared character set. Sending it
    // as a quoted string is what makes a search for a subject with an umlaut in it silently match
    // nothing.
    let needs_charset = terms
        .iter()
        .any(|term| matches!(term, Term::Text(text) if !text.is_ascii()));

    let mut pieces: Vec<Piece> = vec![Piece::Raw("UID SEARCH ")];
    if needs_charset {
        pieces.push(Piece::Raw("CHARSET UTF-8 "));
    }
    // The pieces borrow, so the text they point at has to outlive them.
    let rendered: Vec<(String, bool)> = terms
        .iter()
        .map(|term| match term {
            Term::Word(word) => (format!("{word} "), false),
            Term::Text(text) if needs_charset => (text.clone(), true),
            Term::Text(text) => (format!("{} ", quoted(text)), false),
        })
        .collect();
    for (text, is_literal) in &rendered {
        if *is_literal {
            pieces.push(Piece::Literal(text.as_bytes()));
            pieces.push(Piece::Raw(" "));
        } else {
            pieces.push(Piece::Raw(text));
        }
    }

    let lines = session.pieces(&pieces)?;
    Ok(lines
        .iter()
        .filter(|line| line.keyword() == "SEARCH")
        .flat_map(|line| line.rest().iter().filter_map(Item::number))
        .collect())
}

/// The headers of the given messages, in the order the server sends them.
pub fn summaries(
    session: &mut Session,
    folder: &str,
    uids: &[u32],
) -> Result<Vec<Summary>, String> {
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    session.select(folder)?;
    // `PEEK` so that reading a listing does not mark everything in it as read, which is the single
    // most annoying thing a mail tool can do.
    let lines = session.command(&format!(
        "UID FETCH {} (UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER.FIELDS \
         (FROM TO CC SUBJECT DATE MESSAGE-ID IN-REPLY-TO REFERENCES)])",
        uid_set(uids)
    ))?;

    Ok(lines
        .iter()
        .filter(|line| line.keyword() == "FETCH")
        .filter_map(summary_from)
        .collect())
}

fn summary_from(line: &Line) -> Option<Summary> {
    let fields = line.rest().first()?.list();
    let mut summary = Summary {
        uid: 0,
        from: String::new(),
        to: Vec::new(),
        cc: Vec::new(),
        subject: String::new(),
        date: None,
        message_id: None,
        flags: Vec::new(),
        size: 0,
    };

    // A FETCH answer is a flat list of name then value, and the names may arrive in any order.
    let mut at = 0;
    while at + 1 < fields.len() {
        let name = fields[at].text().to_ascii_uppercase();
        let value = &fields[at + 1];
        match name.as_str() {
            "UID" => summary.uid = value.number().unwrap_or(0),
            "RFC822.SIZE" => summary.size = value.number().unwrap_or(0),
            "FLAGS" => summary.flags = value.list().iter().map(Item::text).collect(),
            "INTERNALDATE" => summary.date = parse_internaldate(&value.text()).ok(),
            _ if name.starts_with("BODY[") => {
                let headers = mime::parse(value.bytes()).headers;
                summary.from = headers.text("from").unwrap_or_default();
                summary.to = addresses(headers.get("to"));
                summary.cc = addresses(headers.get("cc"));
                summary.subject = headers.text("subject").unwrap_or_default();
                summary.message_id = headers.get("message-id").map(bare_id);
                // A `Date:` the sender wrote is what a person means by the date of a message. The
                // server's own INTERNALDATE is when it arrived, and is the fallback.
                if let Some(sent) = headers
                    .get("date")
                    .and_then(|d| net::date::parse_rfc5322(d).ok())
                {
                    summary.date = Some(sent);
                }
            }
            _ => {}
        }
        at += 2;
    }

    (summary.uid > 0).then_some(summary)
}

/// The whole header block of each message, for the checks that read headers a summary leaves out.
///
/// One fetch for all of them rather than one each: a spam check over a hundred messages is one round
/// trip this way and a hundred otherwise.
pub fn headers(
    session: &mut Session,
    folder: &str,
    uids: &[u32],
) -> Result<Vec<(u32, mime::Headers)>, String> {
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    session.select(folder)?;
    let lines = session.command(&format!(
        "UID FETCH {} (UID BODY.PEEK[HEADER])",
        uid_set(uids)
    ))?;

    Ok(lines
        .iter()
        .filter(|line| line.keyword() == "FETCH")
        .filter_map(|line| {
            let fields = line.rest().first()?.list();
            let mut uid = None;
            let mut block = None;
            let mut at = 0;
            while at + 1 < fields.len() {
                let name = fields[at].text().to_ascii_uppercase();
                if name == "UID" {
                    uid = fields[at + 1].number();
                } else if name.starts_with("BODY[") {
                    block = Some(mime::parse(fields[at + 1].bytes()).headers);
                }
                at += 2;
            }
            Some((uid?, block?))
        })
        .collect())
}

/// Split an address header into its addresses.
///
/// A comma inside a quoted display name is not a separator: `"Ann, the boss" <ann@x>` is one address.
pub fn addresses(header: Option<&str>) -> Vec<String> {
    let Some(header) = header else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut angled = false;

    for c in header.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                current.push(c);
            }
            '<' if !quoted => {
                angled = true;
                current.push(c);
            }
            '>' if !quoted => {
                angled = false;
                current.push(c);
            }
            ',' if !quoted && !angled => {
                let one = current.trim();
                if !one.is_empty() {
                    found.push(mime::decode_words(one));
                }
                current.clear();
            }
            _ => current.push(c),
        }
    }
    let one = current.trim();
    if !one.is_empty() {
        found.push(mime::decode_words(one));
    }
    found
}

/// The bare address out of `Ann <ann@example.org>`, lowercased for comparing.
pub fn bare_address(address: &str) -> String {
    let inside = match (address.find('<'), address.rfind('>')) {
        (Some(open), Some(close)) if close > open => &address[open + 1..close],
        _ => address,
    };
    inside.trim().to_ascii_lowercase()
}

/// A Message-ID without its angle brackets.
pub fn bare_id(id: &str) -> String {
    id.trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_owned()
}

/// The whole of one message, as it is on the server.
pub fn raw(session: &mut Session, folder: &str, uid: u32) -> Result<Vec<u8>, String> {
    session.select(folder)?;
    let lines = session.command(&format!("UID FETCH {uid} (BODY.PEEK[])"))?;

    lines
        .iter()
        .filter(|line| line.keyword() == "FETCH")
        .find_map(|line| {
            let fields = line.rest().first()?.list();
            fields
                .chunks(2)
                .find(|pair| {
                    pair.first()
                        .is_some_and(|name| name.text().starts_with("BODY["))
                })
                .and_then(|pair| pair.get(1))
                .map(|value| value.bytes().to_vec())
        })
        .ok_or_else(|| format!("there is no message {uid} in `{folder}`"))
}

/// Add and remove flags on one or many messages, in one command each way.
pub fn set_flags(
    session: &mut Session,
    folder: &str,
    uids: &[u32],
    add: &[String],
    remove: &[String],
) -> Result<(), String> {
    if uids.is_empty() {
        return Err("no messages were named".to_owned());
    }
    session.select(folder)?;
    let set = uid_set(uids);

    for (sign, flags) in [("+", add), ("-", remove)] {
        if flags.is_empty() {
            continue;
        }
        session
            .command(&format!(
                "UID STORE {set} {sign}FLAGS.SILENT ({})",
                flags.join(" ")
            ))
            .map_err(|e| format!("the server refused the flag change: {e}"))?;
    }
    Ok(())
}

/// Move messages to another folder.
///
/// `MOVE` when the server has it, and copy-mark-expunge when it does not. The fallback is what RFC
/// 6851 replaced, and it is not equivalent: the expunge removes every message in the folder already
/// marked deleted, not only these. So it is used only when there is nothing better.
pub fn move_to(
    session: &mut Session,
    folder: &str,
    uids: &[u32],
    target: &str,
) -> Result<(), String> {
    if uids.is_empty() {
        return Err("no messages were named".to_owned());
    }
    session.select(folder)?;
    let set = uid_set(uids);
    let to = quoted(&encode_mailbox(target));

    if session.can("MOVE") {
        session.command(&format!("UID MOVE {set} {to}"))?;
    } else {
        session.command(&format!("UID COPY {set} {to}"))?;
        session.command(&format!("UID STORE {set} +FLAGS.SILENT (\\Deleted)"))?;
        session
            .command(&format!("UID EXPUNGE {set}"))
            .or_else(|_| {
                // UIDPLUS gives an expunge limited to these messages. Without it, the plain EXPUNGE is
                // the only way to finish the move.
                session.command("EXPUNGE")
            })?;
    }
    // The message numbers in the open folder have shifted.
    session.forget_selection();
    Ok(())
}

/// Delete messages: to the Trash folder if there is one, and off the server if there is not.
///
/// Moving to Trash is what a person expects "delete" to mean, and it is the one that can be undone.
/// A server with no Trash folder, or a delete from inside Trash, expunges instead.
pub fn delete(
    session: &mut Session,
    folder: &str,
    uids: &[u32],
    trash: Option<&str>,
) -> Result<&'static str, String> {
    match trash.filter(|trash| !trash.eq_ignore_ascii_case(folder)) {
        Some(trash) => {
            move_to(session, folder, uids, trash)?;
            Ok("moved to the trash")
        }
        None => {
            session.select(folder)?;
            let set = uid_set(uids);
            session.command(&format!("UID STORE {set} +FLAGS.SILENT (\\Deleted)"))?;
            session
                .command(&format!("UID EXPUNGE {set}"))
                .or_else(|_| session.command("EXPUNGE"))?;
            session.forget_selection();
            Ok("removed from the server")
        }
    }
}

/// Put a message into a folder: a draft, or a copy of something just sent.
pub fn append(
    session: &mut Session,
    folder: &str,
    flags: &[&str],
    message: &[u8],
) -> Result<(), String> {
    let head = format!(
        "APPEND {} ({}) ",
        quoted(&encode_mailbox(folder)),
        flags.join(" ")
    );
    session
        .pieces(&[Piece::Raw(&head), Piece::Literal(message)])
        .map(|_| ())
        .map_err(|e| format!("cannot put the message in `{folder}`: {e}"))
}

/// Make a folder. A folder that is already there is not an error: the caller wanted it to exist.
pub fn create(session: &mut Session, folder: &str) -> Result<bool, String> {
    match session.command(&format!("CREATE {}", quoted(&encode_mailbox(folder)))) {
        Ok(_) => Ok(true),
        Err(e) if e.to_ascii_lowercase().contains("exist") => Ok(false),
        Err(e) => Err(format!("cannot make the folder `{folder}`: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imap::parse_items;

    fn line(raw: &[u8]) -> Line {
        Line(parse_items(raw))
    }

    #[test]
    fn a_list_response_yields_the_folder_and_its_role() {
        let sent = folder_from(&line(b"LIST (\\HasNoChildren \\Sent) \"/\" \"Gesendet\""))
            .expect("a folder");
        assert_eq!(sent.name, "Gesendet");
        assert_eq!(sent.delimiter, Some('/'));
        assert_eq!(sent.special_use.as_deref(), Some("\\Sent"));
        assert!(sent.selectable);

        // A container that holds only other folders cannot be opened.
        let holder = folder_from(&line(b"LIST (\\Noselect \\HasChildren) \".\" \"Archive\""))
            .expect("a folder");
        assert!(!holder.selectable);
        assert_eq!(holder.special_use, None);
    }

    /// The name comes back in modified UTF-7 and must not stay that way.
    #[test]
    fn a_folder_name_is_decoded_on_the_way_in() {
        let folder = folder_from(&line(
            b"LIST (\\HasNoChildren) \"/\" \"Gel&APY-schte Objekte\"",
        ))
        .expect("a folder");
        assert_eq!(folder.name, "Gelöschte Objekte");
    }

    /// The flag wins over the name, because the name is in whatever language the account is set up in.
    #[test]
    fn a_role_is_found_by_flag_first_and_by_name_only_as_a_fallback() {
        let flagged = Folder {
            name: "Sendt e-post".to_owned(),
            delimiter: Some('/'),
            special_use: Some("\\Sent".to_owned()),
            selectable: true,
        };
        let named = Folder {
            name: "Sent".to_owned(),
            delimiter: Some('/'),
            special_use: None,
            selectable: true,
        };

        let both = vec![named.clone(), flagged.clone()];
        assert_eq!(
            by_role(&both, "\\Sent", SENT_NAMES).expect("found").name,
            "Sendt e-post"
        );

        // With no flag anywhere, the name list is what is left.
        let only_named = vec![named];
        assert_eq!(
            by_role(&only_named, "\\Sent", SENT_NAMES)
                .expect("found")
                .name,
            "Sent"
        );

        // And a folder that is neither is not found, rather than the first folder being guessed at.
        let neither = vec![Folder {
            name: "Projects".to_owned(),
            delimiter: Some('/'),
            special_use: None,
            selectable: true,
        }];
        assert!(by_role(&neither, "\\Sent", SENT_NAMES).is_none());
    }

    #[test]
    fn a_fetch_answer_becomes_a_summary() {
        let raw = b" 7 FETCH (UID 991 RFC822.SIZE 4096 FLAGS (\\Seen $label1) \
INTERNALDATE \"21-Aug-2026 14:30:00 +0200\" BODY[HEADER.FIELDS (FROM SUBJECT)] {96}\r\n\
From: =?utf-8?q?Gr=C3=BC=C3=9Fe?= <a@b.c>\r\nSubject: Rechnung\r\nMessage-ID: <x1@b.c>\r\n\r\n)";
        let summary = summary_from(&line(raw)).expect("a summary");

        assert_eq!(summary.uid, 991);
        assert_eq!(summary.size, 4096);
        assert_eq!(summary.from, "Grüße <a@b.c>");
        assert_eq!(summary.subject, "Rechnung");
        assert_eq!(summary.message_id.as_deref(), Some("x1@b.c"));
        assert!(summary.seen());
        assert_eq!(summary.keywords(), ["$label1"]);
        assert_eq!(summary.date.expect("a date").iso(), "2026-08-21T12:30:00Z");
    }

    /// A comma inside a display name is not a separator between addresses.
    #[test]
    fn an_address_list_splits_only_where_it_should() {
        assert_eq!(
            addresses(Some("\"Ann, the boss\" <ann@x.org>, bob@y.org")),
            ["\"Ann, the boss\" <ann@x.org>", "bob@y.org"]
        );
        assert_eq!(addresses(Some("one@x.org")), ["one@x.org"]);
        assert_eq!(addresses(None), Vec::<String>::new());
    }

    #[test]
    fn a_bare_address_comes_out_of_a_display_name() {
        assert_eq!(bare_address("Ann <Ann@Example.ORG>"), "ann@example.org");
        assert_eq!(bare_address("plain@example.org"), "plain@example.org");
        assert_eq!(bare_id("<abc@example.org>"), "abc@example.org");
        assert_eq!(bare_id("abc@example.org"), "abc@example.org");
    }

    /// A search with no terms matches the whole folder, which the delete tools must be able to see.
    #[test]
    fn an_empty_search_says_it_is_empty_and_falls_back_to_all() {
        let nothing = Criteria::default();
        assert!(nothing.is_empty());
        assert!(matches!(nothing.terms().as_slice(), [Term::Word(word)] if word == "ALL"));

        let something = Criteria {
            from: Some("a@b.c".to_owned()),
            ..Criteria::default()
        };
        assert!(!something.is_empty());

        // A blank term is no term. `FROM ""` would match the whole folder, past the guard.
        let blank = Criteria {
            from: Some("  ".to_owned()),
            ..Criteria::default()
        };
        assert!(blank.is_empty());
        assert!(matches!(blank.terms().as_slice(), [Term::Word(word)] if word == "ALL"));
    }

    /// Several keywords are an OR, which IMAP writes in prefix form. Getting the count of `OR`s wrong
    /// makes the server reject the whole search.
    #[test]
    fn several_keywords_become_a_prefix_or() {
        let words = |criteria: &Criteria| -> Vec<String> {
            criteria
                .terms()
                .iter()
                .map(|term| match term {
                    Term::Word(word) => word.clone(),
                    Term::Text(text) => format!("<{text}>"),
                })
                .collect()
        };

        let one = Criteria {
            keywords: vec!["$a".to_owned()],
            ..Criteria::default()
        };
        assert_eq!(words(&one), ["KEYWORD $a"]);

        let three = Criteria {
            keywords: vec!["$a".to_owned(), "$b".to_owned(), "$c".to_owned()],
            ..Criteria::default()
        };
        assert_eq!(
            words(&three),
            ["OR", "OR", "KEYWORD $a", "KEYWORD $b", "KEYWORD $c"]
        );

        let excluded = Criteria {
            un_keywords: vec!["$a".to_owned(), "$b".to_owned()],
            ..Criteria::default()
        };
        assert_eq!(
            words(&excluded),
            ["NOT", "(", "OR", "KEYWORD $a", "KEYWORD $b", ")"]
        );
    }

    #[test]
    fn a_status_answer_is_read_whatever_order_the_counts_arrive_in() {
        let items =
            parse_items(b"STATUS \"INBOX\" (UNSEEN 3 MESSAGES 42 UIDNEXT 100 UIDVALIDITY 7)");
        let line = Line(items);
        let fields = line
            .rest()
            .iter()
            .find(|item| matches!(item, Item::List(_)))
            .expect("counts");
        let mut status = Status::default();
        for pair in fields.list().chunks(2) {
            let [name, value] = pair else { continue };
            let Some(number) = value.number() else {
                continue;
            };
            match name.text().to_ascii_uppercase().as_str() {
                "MESSAGES" => status.messages = number,
                "UNSEEN" => status.unseen = number,
                "UIDNEXT" => status.uid_next = number,
                "UIDVALIDITY" => status.uid_validity = number,
                _ => {}
            }
        }
        assert_eq!(
            (status.messages, status.unseen, status.uid_next),
            (42, 3, 100)
        );
    }
}
