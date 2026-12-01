//! Mail on an IMAP server: searched, read, filed, and sent where it lives.
//!
//! Nothing is mirrored here. A search is a `SEARCH` on the server and reading a message is a `FETCH`,
//! so what a tool reports is what is in the mailbox at that moment, and mail that arrived a second ago
//! is in the next answer. There is no index to rebuild, no sync to be behind, and nothing to go stale.
//! The cost is that every mail tool needs the network. The status card does not: it is built from the
//! account settings alone, so the Cockpit page loads whether the servers are up or not.
//!
//! Several accounts, because a person has several. Each is a host, a user, and a password; every tool
//! takes an `account`, and with only one set up it may be left out.
//!
//! Two doors. The bare `mcp-imap.sock` is the mail: reading, searching, filing, sending, and the two
//! spam checks that only look. `mcp-imap-admin.sock` is the account - which server, which password -
//! and the sweeps that delete in bulk. An agent given the mail door cannot change where the daemon
//! signs in, cannot read a password back, and cannot empty a folder with one call.
//!
//! ```text
//! agent  --> ncat -U           --> mcp-imap.sock       --> the mail
//! person --> the Cockpit page   --> mcp-imap-admin.sock --> the accounts, and the sweeps
//! ```

mod accounts;
mod admin;
mod imap;
mod lists;
mod mail;
mod markdown;
mod mime;
mod offered;
mod prompts;
mod smtp;
mod spam;
mod tools;

use mcp::{Arg, Door, Hints, Mcp, Prompt, Tool, Value, json};

/// One switch of `offer_tools`: a position, with the person-facing name of each beside its value.
/// `order` is where it goes on the Cockpit page, because a schema arrives in name order.
fn switch_arg(order: u32, description: &str) -> Value {
    json!({
        "type": "string",
        "description": description,
        "order": order,
        "oneOf": [
            { "const": "hidden", "title": "Disabled" },
            { "const": "free", "title": "Enabled, no consent" },
            { "const": "soft", "title": "Enabled, soft consent" },
            { "const": "enforced", "title": "Enabled, enforced consent" },
        ],
    })
}

/// The `account` argument nearly every tool takes.
fn account_arg() -> Value {
    // The schema is built on every listing, so the accounts that exist right now are the choices. A
    // caller sees which ids are valid, and the Cockpit page draws a list to pick from rather than a
    // box to type an id into.
    let known: Vec<Value> = accounts::all()
        .unwrap_or_default()
        .iter()
        .map(|account| json!({ "const": account.id, "title": account.name }))
        .collect();
    let mut arg = json!({
        "type": "string",
        "description": "Which account, by its id or its name. May be left out when only one is set up.",
    });
    if !known.is_empty() {
        arg["oneOf"] = json!(known);
    }
    arg
}

/// A password argument. `format: "password"` is what makes the Cockpit form mask the box.
fn password_arg(description: &str) -> Value {
    json!({ "type": "string", "format": "password", "description": description })
}

/// The `folder` argument, which defaults to the inbox.
fn folder_arg() -> Value {
    json!({
        "type": "string",
        "description": "The folder, exactly as `list_folders` gives it. Defaults to INBOX.",
    })
}

/// The `uid` argument for the tools that take one message or many.
fn uids_arg(what: &str) -> Value {
    json!({
        "description": format!("One message number to {what}, or a list of them to {what} in one go."),
        "anyOf": [
            { "type": "integer" },
            { "type": "array", "items": { "type": "integer" } },
        ],
    })
}

/// The arguments the two message-composing tools share.
fn compose_args() -> Value {
    json!({
        "to": { "description": "Who it goes to. One address, a comma-separated list, or an array.", "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }] },
        "cc": { "description": "Who is copied.", "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }] },
        "bcc": { "description": "Who is quietly copied. The account may carry a standing BCC list of its own, applied to everything it sends and merged with whatever is given here; `list_accounts` shows it.", "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }] },
        "subject": { "type": "string" },
        "text": { "type": "string", "description": "The message, as plain text." },
        "html": { "type": "string", "description": "The message as HTML. Give `text` as well so a reader without HTML still gets it." },
        "attachments": { "description": "Files on this machine to attach, each by its absolute path. The file name and the type come from the path.", "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }] },
    })
}

/// The rule every tool that sends mail carries, as the last paragraph of its description.
///
/// It goes with the tool because a client puts the description in front of the model on every
/// `tools/list`. The model meets the rule at each listing, so a long conversation cannot drift away
/// from it. The door says it again in its instructions. Both appear only while the `sending` switch
/// is `soft` or `enforced`.
///
/// One yes, to the message as shown. The person must see the final text, because a text that the
/// agent wrote from dictation can differ from what the person said. A person who wants no question
/// can say so, and then the agent reports what it sent.
const ASK_BEFORE_SENDING: &str = "STOP. This leaves the machine and cannot be recalled. First show \
    the person the exact final message: the wording word for word, the recipients, and the \
    attachments. Do this also when the person dictated the message, because dictation can change \
    words. Send only after a clear yes to that shown message. One yes is enough, and it covers only \
    that message. A request to write a draft, or to change one, is not a yes to send. \"ok\", a \
    thumbs up, or no objection is not a yes. The exception is explicit blanket consent to send \
    without showing, such as \"send it without showing it to me\" or \"work autonomously and send \
    without asking me\". Then keep to the scope the person named, and report afterwards what you \
    sent, word for word. A general go-ahead such as \"handle my mail\" is not blanket consent. If \
    they say no, do not rephrase it and ask again. While the wording is still being agreed, use \
    `save_draft`, which sends nothing; with `reply_to` or `forward` it drafts an answer or a \
    forward.";

/// The rule every tool that deletes or files mail carries. One yes, to this exact action.
///
/// It is shorter than [`ASK_BEFORE_SENDING`] because nothing leaves the machine and the trash
/// usually holds what went. On the mail door it appears only while the tool's switch, `filing` or
/// `deleting`, is `soft` or `enforced`. The sweeps on the admin door always carry it.
const ASK_FIRST: &str = "Do not call this until the person has said yes to this exact action. Tell \
    them what it changes and how much of it, then wait for a clear yes. \"ok\" or no objection is \
    not a yes. If they say no, do not rephrase it and ask again.";

const MAIL_TOOLS: &[Tool] = &[
    Tool::new(
        "list_accounts",
        "Which mail accounts are set up, and this machine's clock and zone. Every other tool takes one \
         of these, though `account` may be left out when there is only one. An account's `bcc` is the \
         standing list it quietly copies on everything it sends.",
        || json!({ "type": "object", "additionalProperties": false }),
        tools::list_accounts,
    )
    .titled("List the accounts")
    .doing(Hints::READS)
    .grouped("Listing"),
    Tool::new(
        "list_folders",
        "Every folder, with its role, plus this machine's clock and zone. Read this before searching \
         or filing: folder names differ by provider and by language, and `role` (\\Sent, \\Trash, \
         \\Junk, \\Archive, \\Drafts) is the language-independent way to find the one you mean.",
        || json!({ "type": "object", "properties": { "account": account_arg() } }),
        tools::list_folders,
    )
    .titled("List the folders")
    .doing(Hints::READS.networked()),
    Tool::new(
        "folder_status",
        "How many messages a folder holds, how many are unread, and which custom keywords it will \
         keep.",
        || json!({ "type": "object", "properties": { "account": account_arg(), "folder": folder_arg() } }),
        tools::folder_status,
    )
    .titled("Look at a folder")
    .doing(Hints::READS.networked()),
    Tool::new(
        "unread_count",
        "How much unread mail there is, in total and per folder. Answer \"how many unread do I have\" \
         with this rather than by searching.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folders": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Only these folders. Leave it out for all of them.",
                    },
                },
            })
        },
        tools::unread_count,
    )
    .titled("Count the unread mail")
    .doing(Hints::READS.networked()),
    Tool::new(
        "search",
        "Find messages by sender, recipient, subject, body text, date, or read and flagged state. The \
         server does the searching. Returns headers only, newest first; call `read` for a message's \
         text. For the newest mail with no rule, `latest` is cheaper.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": folder_arg(),
                    "all_folders": { "type": "boolean", "description": "Search every folder instead of one. Use it when a message may have been filed away and you do not know where. Trash, Junk and Drafts are left out unless asked for." },
                    "include_trash": { "type": "boolean", "description": "With `all_folders`, also search the trash." },
                    "include_junk": { "type": "boolean", "description": "With `all_folders`, also search the junk folder." },
                    "include_drafts": { "type": "boolean", "description": "With `all_folders`, also search the drafts." },
                    "from": { "type": "string", "description": "Text in the sender, such as a name or a domain." },
                    "to": { "type": "string", "description": "Text in the recipients." },
                    "subject": { "type": "string", "description": "Text in the subject." },
                    "body": { "type": "string", "description": "Text in the message body. Slower: the server reads every message." },
                    "since": { "type": "string", "description": "On or after this date, as 2026-08-21. A date with no zone means the day here." },
                    "before": { "type": "string", "description": "Before this date, as 2026-08-21." },
                    "read": { "type": "boolean", "description": "true for read messages, false for unread." },
                    "flagged": { "type": "boolean", "description": "true for flagged messages, false for unflagged. Some servers and clients also write a custom keyword such as $MailFlagBit0 or a colour label when a message is starred, so a message can look flagged without carrying \\Flagged: read `keywords` in the result before concluding it is not." },
                    "keywords": { "type": "array", "items": { "type": "string" }, "description": "Match any of these custom keywords. `folder_status` lists what a folder keeps." },
                    "not_keywords": { "type": "array", "items": { "type": "string" }, "description": "Exclude messages carrying any of these custom keywords." },
                    "limit": { "type": "integer", "description": "How many to return. Default 50, most 500." },
                },
            })
        },
        tools::search,
    )
    .titled("Search the mail")
    .doing(Hints::READS.networked()),
    Tool::new(
        "latest",
        "The newest messages in a folder, headers only. This is the answer to \"what just came in\".",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": folder_arg(),
                    "count": { "type": "integer", "description": "How many. Default 10, most 200." },
                },
            })
        },
        tools::latest,
    )
    .titled("The newest mail")
    .doing(Hints::READS.networked()),
    Tool::new(
        "read",
        "One whole message: its text, who it is from and to, and what it carries. Reading does not \
         mark it read. The body comes back as Markdown by default, because most mail is HTML and the \
         markup is not worth reading.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": folder_arg(),
                    "uid": { "type": "integer", "description": "The message number, from `search` or `latest`." },
                    "format": {
                        "type": "string",
                        "enum": ["markdown", "text", "html", "auto"],
                        "description": "markdown (default) converts the HTML; text is the plain part; html is the markup as sent; auto takes the plain part when there is a real one.",
                    },
                    "max_length": { "type": "integer", "description": "Longest body to return, in characters. Default 10000." },
                    "headers": { "type": "boolean", "description": "Also return every raw header, for looking at where a message came from." },
                },
                "required": ["uid"],
            })
        },
        tools::read,
    )
    .titled("Read a message")
    .doing(Hints::READS.networked()),
    Tool::new(
        "save_attachment",
        "Write one attachment to a file and return its path. The file is not sent back through this \
         conversation: it is on the same machine, so a path is what is useful and a copy is not.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": folder_arg(),
                    "uid": { "type": "integer", "description": "The message number." },
                    "filename": { "type": "string", "description": "Which attachment, by the name `read` listed." },
                    "directory": { "type": "string", "description": "Where to put it. Must be an absolute path. Defaults to ~/Downloads/mail." },
                },
                "required": ["uid", "filename"],
            })
        },
        tools::save_attachment,
    )
    .titled("Save an attachment")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "flags",
        "Add and remove flags on one or many messages, in one command. The system flags are \\Seen \
         (read), \\Flagged (starred), \\Answered, and \\Draft; anything without a backslash is a \
         custom keyword, such as a colour label. To mark mail read, add \\Seen; to unread it, remove \
         \\Seen.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": folder_arg(),
                    "uid": uids_arg("flag"),
                    "add": { "type": "array", "items": { "type": "string" }, "description": "Flags to set, such as [\"\\\\Seen\"]. Not every server keeps every custom keyword: `folder_status` lists the ones this folder will keep, and one outside that list may be dropped without an error." },
                    "remove": { "type": "array", "items": { "type": "string" }, "description": "Flags to clear." },
                },
                "required": ["uid"],
            })
        },
        tools::flags,
    )
    .titled("Flag messages")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "move",
        "File one or many messages into another folder.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": folder_arg(),
                    "uid": uids_arg("move"),
                    "to": { "type": "string", "description": "The folder to move them into." },
                    "create": { "type": "boolean", "description": "Make the destination folder if it is not there. Default false." },
                },
                "required": ["uid", "to"],
            })
        },
        tools::move_messages,
    )
    .consenting(ASK_FIRST)
    .titled("File messages away")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "delete",
        "Delete one or many messages you have identified. They go to the trash where the server \
         has one, so this can usually be undone. To remove mail in bulk by a rule, the sweeps on \
         the admin door preview first.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": folder_arg(),
                    "uid": uids_arg("delete"),
                },
                "required": ["uid"],
            })
        },
        tools::delete,
    )
    .consenting(ASK_FIRST)
    .titled("Delete messages")
    .doing(Hints::DESTROYS.networked()),
    Tool::new(
        "create_folder",
        "Make a folder. Most servers make the parent folders too, so `Archive/2026/08` works in one \
         call.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": { "type": "string", "description": "The full path of the folder to make." },
                },
                "required": ["folder"],
            })
        },
        tools::create_folder,
    )
    .titled("Make a folder")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "send",
        "Send a new message. A copy is filed in the Sent folder unless the account says \
         otherwise. To answer an existing message use `reply`, which keeps the thread together.",
        || {
            let mut schema = json!({ "type": "object", "required": ["subject"] });
            schema["properties"] = compose_args();
            schema["properties"]["account"] = account_arg();
            schema
        },
        tools::send,
    )
    .consenting(ASK_BEFORE_SENDING)
    .titled("Send a message")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "reply",
        "Reply to a message. The subject and the threading headers are taken from the original, \
         so a mail client shows your answer under it, and so is the recipient unless `to` is \
         given.",
        || {
            let mut schema = json!({ "type": "object", "required": ["uid"] });
            schema["properties"] = compose_args();
            schema["properties"]["account"] = account_arg();
            schema["properties"]["folder"] = folder_arg();
            schema["properties"]["uid"] = json!({ "type": "integer", "description": "The message to answer." });
            schema["properties"]["all"] = json!({ "type": "boolean", "description": "Answer everybody on the original, not only the sender. Your own address is left out." });
            schema
        },
        tools::reply,
    )
    .consenting(ASK_BEFORE_SENDING)
    .titled("Reply to a message")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "forward",
        "Pass a message on to somebody else, quoted below whatever you add, with its attachments.",
        || {
            let mut schema = json!({ "type": "object", "required": ["uid", "to"] });
            schema["properties"] = compose_args();
            schema["properties"]["account"] = account_arg();
            schema["properties"]["folder"] = folder_arg();
            schema["properties"]["uid"] = json!({ "type": "integer", "description": "The message to pass on." });
            schema
        },
        tools::forward,
    )
    .consenting(ASK_BEFORE_SENDING)
    .titled("Forward a message")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "save_draft",
        "Write a message and keep it in the Drafts folder without sending it. This sends nothing, so \
         it is how you put a draft in front of a person while the wording is still being agreed. \
         With `reply_to` the draft answers that message: the subject, the recipient and the \
         threading headers come from the original, as in `reply`. With `forward` the draft passes \
         that message on: it is quoted below your text and its attachments go along, as in \
         `forward`.",
        || {
            let mut schema = json!({ "type": "object" });
            schema["properties"] = compose_args();
            schema["properties"]["account"] = account_arg();
            schema["properties"]["reply_to"] = json!({ "type": "integer", "description": "The message to draft an answer to." });
            schema["properties"]["forward"] = json!({ "type": "integer", "description": "The message to draft a forward of." });
            schema["properties"]["folder"] = json!({ "type": "string", "description": "The folder that message is in, exactly as `list_folders` gives it. Defaults to INBOX." });
            schema["properties"]["all"] = json!({ "type": "boolean", "description": "With `reply_to`: answer everybody on the original, not only the sender. Your own address is left out." });
            schema["properties"]["keep_in"] = json!({ "type": "string", "description": "Where to keep the draft. Defaults to the Drafts folder." });
            schema
        },
        tools::save_draft,
    )
    .titled("Save a draft")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "find_thread",
        "The other messages in one message's conversation. Use it to catch a reply that arrived after \
         the rest of a thread was filed away.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": folder_arg(),
                    "uid": { "type": "integer", "description": "The message whose conversation to follow." },
                    "search_folder": { "type": "string", "description": "Which folder to look in. Defaults to the one the message is in." },
                    "limit": { "type": "integer", "description": "How many to return. Default 50." },
                },
                "required": ["uid"],
            })
        },
        tools::find_thread,
    )
    .titled("Follow a conversation")
    .doing(Hints::READS.networked()),
    Tool::new(
        "find_by_message_id",
        "Find a message by its Message-ID, whichever folder it is now in. A message number belongs to \
         one folder and stops working once the message is filed elsewhere; a Message-ID never changes.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "message_id": { "type": "string", "description": "The Message-ID, with or without its angle brackets." },
                    "folders": { "type": "array", "items": { "type": "string" }, "description": "Look only in these, in this order." },
                },
                "required": ["message_id"],
            })
        },
        tools::find_by_message_id,
    )
    .titled("Find a message anywhere")
    .doing(Hints::READS.networked()),
    Tool::new(
        "check_spam",
        "Look through a folder for spam and say why for each message. Two kinds of check: the sender's \
         domain, and what the receiving server already recorded about SPF, DKIM and DMARC. Nothing is \
         deleted; the reasons are there for you to disagree with.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": folder_arg(),
                    "limit": { "type": "integer", "description": "How many of the newest to check. Default 100, most 500." },
                    "check_headers": { "type": "boolean", "description": "Also read each message's headers, which catches a fresh domain no list knows. One extra round trip. Default true." },
                    "from": { "type": "string", "description": "Only messages from this sender." },
                    "since": { "type": "string", "description": "Only messages since this date, as 2026-08-21." },
                },
            })
        },
        tools::check_spam,
    )
    .titled("Check for spam")
    .doing(Hints::READS.networked()),
    Tool::new(
        "domain_stats",
        "Who sends you the most mail in a folder. This is how you find the newsletter worth stopping.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": folder_arg(),
                    "limit": { "type": "integer", "description": "How many of the newest to look at. Default 500." },
                    "at_least": { "type": "integer", "description": "Only domains that sent at least this many. Default 2." },
                },
            })
        },
        tools::domain_stats,
    )
    .titled("Who sends the most")
    .doing(Hints::READS.networked()),
];

const ADMIN_TOOLS: &[Tool] = &[
    Tool::new(
        "add_account",
        "Add a mail account, with its password. The submission server is guessed from the IMAP one \
         when it is not given. Nothing ever reads a password back out: no tool returns one, and the \
         status card says only whether one is stored.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "What to call it, such as Work or Privat." },
                    "host": { "type": "string", "description": "The IMAP server, such as imap.example.org." },
                    "port": { "type": "integer", "description": "The IMAP port. Default 993, which is TLS. 143 upgrades with STARTTLS." },
                    "user": { "type": "string", "description": "The name the server knows you by, often your address." },
                    "address": { "type": "string", "description": "The address to send from, if it differs from the user name." },
                    "smtp_host": { "type": "string", "description": "The submission server. Guessed from the IMAP host when left out." },
                    "smtp_port": { "type": "integer", "description": "The submission port. Default 587 (STARTTLS); 465 is TLS from the start." },
                    "smtp_user": { "type": "string", "description": "A different user name for sending, if the provider wants one." },
                    "password": password_arg("The password. Many providers want an application password here rather than the one you log in with."),
                    "smtp_password": password_arg("A different password for sending, if the provider wants one. Otherwise the mail password is used for both."),
                },
                "required": ["name", "host", "user"],
            })
        },
        admin::add_account,
    )
    .titled("Add an account")
    .doing(Hints::WRITES),
    Tool::new(
        "update_account",
        "Change an account, or its password. Only the fields given are changed. Empty text clears \
         `smtp_user` or `sent_folder`; an empty `bcc` list clears the quiet copies.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "name": { "type": "string" },
                    "host": { "type": "string" },
                    "port": { "type": "integer" },
                    "user": { "type": "string" },
                    "address": { "type": "string" },
                    "smtp_host": { "type": "string" },
                    "smtp_port": { "type": "integer" },
                    "smtp_user": { "type": "string", "description": "Empty text clears it." },
                    "sent_folder": { "type": "string", "description": "Where to file sent mail, when the server advertises no Sent folder. Empty text goes back to finding it." },
                    "save_to_sent": { "type": "boolean", "description": "Keep a copy of everything sent. Default true." },
                    "bcc": { "type": "array", "items": { "type": "string" }, "description": "Addresses quietly copied on everything this account sends. An empty list clears them." },
                    "password": password_arg("A new password. Leave it out to keep the stored one."),
                    "smtp_password": password_arg("A new password for sending only. Leave it out to keep what is stored."),
                },
                "required": ["account"],
            })
        },
        admin::update_account,
    )
    .titled("Change an account")
    .doing(Hints::WRITES),
    Tool::new(
        "remove_account",
        "Forget an account and delete its password from the keyring. The mail on the server is \
         untouched.",
        || {
            json!({
                "type": "object",
                "properties": { "account": account_arg() },
                "required": ["account"],
            })
        },
        admin::remove_account,
    )
    .consenting(ASK_FIRST)
    .titled("Remove an account")
    .doing(Hints::DESTROYS)
    .confirming(),
    Tool::new(
        "test_account",
        "Sign in and report what is there. This is the call that proves the host, the user name, and \
         the password work together.",
        || {
            json!({
                "type": "object",
                "properties": { "account": account_arg() },
                "required": ["account"],
            })
        },
        admin::test_account,
    )
    .titled("Test an account")
    .doing(Hints::READS.networked()),
    Tool::new(
        "offer_tools",
        "Which mail tools an agent gets. `sending` covers the tools that send mail. `filing` covers \
         the tool that moves a message. `deleting` covers the tool that deletes one. Each takes \
         one of four values.\n\n\
         `hidden` hides the tools. An agent does not see them, and a call to one fails.\n\n\
         `free` is no consent. The agent gets the tools, and nothing tells it to ask the person \
         first.\n\n\
         `soft` is soft consent. The agent gets the tools, and each tool's own description tells it \
         to show the person what it will do and to wait for a yes. Agents usually obey that. \
         Nothing makes them.\n\n\
         `enforced` is enforced consent. The agent gets the tools, and each one is marked so that \
         the client must put every call to the person, whatever the agent decides. Claude Code \
         obeys the mark today; other clients ignore it.\n\n\
         This tool changes only the values you give it.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "sending": switch_arg(1, "`send`, `reply`, and `forward`. A sent mail cannot be recalled. `save_draft` is always available, because it sends nothing."),
                    "filing": switch_arg(2, "`move`. The message stays on the server, in a different folder."),
                    "deleting": switch_arg(3, "`delete`. A delete goes to the trash where the server has one."),
                },
            })
        },
        admin::offer_tools,
    )
    .titled("Active consent")
    .doing(Hints::WRITES)
    .grouped("Active consent"),
    Tool::new(
        "spam_lists",
        "The two domain lists: always spam, and never spam. The allow list wins over every other check.",
        || json!({ "type": "object", "additionalProperties": false }),
        admin::spam_lists,
    )
    .titled("The spam lists")
    .doing(Hints::READS)
    .grouped("Spam"),
    Tool::new(
        "edit_spam_list",
        "Add domains to one of the lists, or take them off. An address is accepted where a domain is \
         wanted, and its domain is used.",
        || {
            // The schema is built on every listing, so `remove` offers the domains that are on the
            // lists right now. A caller picks from them, and the Cockpit page shows them as a list.
            let listed = lists::load().unwrap_or_default();
            let known: Vec<&String> = listed.spam.iter().chain(listed.allowed.iter()).collect();
            json!({
                "type": "object",
                "properties": {
                    "list": { "type": "string", "enum": ["spam", "allowed"], "description": "Which list to change." },
                    "add": { "type": "array", "items": { "type": "string" }, "description": "Domains to add." },
                    "remove": { "type": "array", "items": { "type": "string", "enum": known }, "description": "Domains to take off, from those on the lists now." },
                },
                "required": ["list"],
            })
        },
        admin::edit_spam_list,
    )
    .titled("Edit a spam list")
    .doing(Hints::WRITES)
    .grouped("Spam"),
    Tool::new(
        "delete_spam",
        "Delete everything the spam checks flag at or above a confidence. Shows what it would \
         delete and deletes nothing until called again with `preview: false`. Never pass \
         `preview: false` until the person has read the preview and said yes to it.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": { "type": "string", "description": "Which folder. Defaults to INBOX." },
                    "confidence": { "type": "string", "enum": ["high", "medium", "low"], "description": "The weakest reason worth deleting on. Default high." },
                    "limit": { "type": "integer", "description": "How many of the newest to check. Default 500." },
                    "preview": { "type": "boolean", "default": true, "description": "true, the default, shows what would go. false deletes." },
                },
            })
        },
        admin::delete_spam,
    )
    .consenting(ASK_FIRST)
    .titled("Delete the spam")
    .doing(Hints::DESTROYS.networked())
    .confirming()
    .grouped("Delete"),
    Tool::new(
        "delete_by_domain",
        "Delete every message in a folder from one domain. Shows what it would delete and \
         deletes nothing until called again with `preview: false`. Never pass `preview: false` \
         until the person has read the preview and said yes to it.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": { "type": "string", "description": "Which folder. Defaults to INBOX." },
                    "domain": { "type": "string", "description": "The domain, such as newsletter.example.org." },
                    "preview": { "type": "boolean", "default": true, "description": "true, the default, shows what would go. false deletes." },
                },
                "required": ["domain"],
            })
        },
        admin::delete_by_domain,
    )
    .consenting(ASK_FIRST)
    .titled("Delete everything from a domain")
    .doing(Hints::DESTROYS.networked())
    .confirming()
    .grouped("Delete"),
    Tool::new(
        "delete_by_search",
        "Delete every message matching a rule. At least one of the rules is required: with none \
         of them this would match the whole folder. Shows what it would delete and deletes \
         nothing until called again with `preview: false`. Never pass `preview: false` until the \
         person has read the preview and said yes to it.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "account": account_arg(),
                    "folder": { "type": "string", "description": "Which folder. Defaults to INBOX." },
                    "from": { "type": "string", "description": "Text in the sender." },
                    "to": { "type": "string", "description": "Text in the recipients." },
                    "subject": { "type": "string", "description": "Text in the subject." },
                    "since": { "type": "string", "description": "On or after this date, as 2026-08-21. A date with no zone means the day here." },
                    "before": { "type": "string", "description": "Before this date, as 2026-08-21." },
                    "preview": { "type": "boolean", "default": true, "description": "true, the default, shows what would go. false deletes." },
                },
            })
        },
        admin::delete_by_search,
    )
    .consenting(ASK_FIRST)
    .titled("Delete by a rule")
    .doing(Hints::DESTROYS.networked())
    .confirming()
    .grouped("Delete"),
    Tool::new(
        "list_accounts",
        "Every account and its settings, including whether a password is stored. The password itself \
         is never returned by anything.",
        || json!({ "type": "object", "additionalProperties": false }),
        admin::list_accounts,
    )
    .titled("List the accounts")
    .doing(Hints::READS),
];

/// What the mail door offers right now: every mail tool, minus the ones a switch turned off. A tool
/// carries the consent marker when its switch says `enforced`, and its consent paragraph when its
/// switch says `soft` or `enforced`.
fn mail_tools() -> Vec<Tool> {
    let offered = offered::offered();
    MAIL_TOOLS
        .iter()
        .filter_map(|tool| {
            let switch = match tool.name {
                "send" | "reply" | "forward" => offered.sending,
                "move" => offered.filing,
                "delete" => offered.deleting,
                _ => offered::Switch::Soft,
            };
            if switch == offered::Switch::Hidden {
                return None;
            }
            let mut tool = tool.clone();
            tool.confirm = switch == offered::Switch::Enforced;
            if !switch.asks() {
                tool.consent = None;
            }
            Some(tool)
        })
        .collect()
}

/// What a client that connects to the mail door is told. The paragraph about a yes before sending is
/// there only while the `sending` switch is `soft` or `enforced`, the same as on the tools.
fn mail_instructions() -> String {
    let sending = if offered::offered().sending.asks() {
        "Nothing goes out without the person saying so. Before `send`, `reply` or `forward`, show \
         the person the exact final message, word for word, with the recipients and the \
         attachments. Do this also when they dictated it, because dictation can change words. Send \
         only after a clear yes to that shown message. The yes does not carry over to the next \
         message. The exception is explicit blanket consent to send without showing, such as \
         \"send it without showing it to me\": keep to the scope the person named, and report \
         afterwards what you sent, word for word. A general go-ahead such as \"handle my mail\" is \
         not blanket consent. "
    } else {
        ""
    };
    format!(
        "Mail on an IMAP server, read live rather than from a local copy. Call `list_folders` \
         first: folder names differ by provider and by language, so match on the `role` field \
         (\\Sent, \\Trash, \\Junk, \\Archive, \\Drafts) rather than on the name. It also reports \
         this machine's clock and zone. Reading a message does not mark it read. `read` returns \
         the body as Markdown by default. `delete` moves messages to the trash where the server \
         has one. Times come back as the local wall clock with its offset; write one the same \
         way, or with a Z, or with no zone at all, which is read as local. {sending}`save_draft` \
         sends nothing, so use it while the wording is still being agreed; with `reply_to` or \
         `forward` it drafts an answer or a forward. A missing send, delete or move tool means \
         the person has switched it off on the Mail page; ask them, rather than look for \
         another way. If the person says no to a call, do not rephrase it and ask again; ask them \
         what they want instead. Do not reach this daemon by any other route, such as a script on \
         its socket: that is the same act without the person's yes."
    )
}

// ---- the slash commands a person picks -------------------------------------------------------------

const TRIAGE_ARGS: &[Arg] = &[
    Arg::new(
        "account",
        "Which account, by id or name. May be left out when only one is set up.",
    ),
    Arg::new("folder", "Which folder. Defaults to INBOX."),
    Arg::new(
        "since",
        "Only mail from this date on, as 2026-08-21. Without it, whatever is unread.",
    ),
];

const DRAFT_REPLY_ARGS: &[Arg] = &[
    Arg::new(
        "message",
        "Which message to answer: a Message-ID, or enough of the sender and subject to find it.",
    )
    .required(),
    Arg::new("point", "What you want the reply to get across."),
];

const WAITING_ON_ARGS: &[Arg] = &[
    Arg::new(
        "account",
        "Which account, by id or name. May be left out when only one is set up.",
    ),
    Arg::new("days", "How far back to look. Defaults to 14 days."),
];

/// Three commands, each for a job where the instruction is long and the order of the calls matters.
/// `draft_reply` is also where the rule against sending unapproved mail is repeated once more.
const PROMPTS: &[Prompt] = &[
    Prompt::new(
        "triage",
        "Sort the mail into what needs a reply, what needs an action, what can wait, and what is \
         junk. Reports only, and changes nothing.",
        TRIAGE_ARGS,
        prompts::triage,
    )
    .titled("Triage the mail")
    .suggesting(prompts::suggest),
    Prompt::new(
        "draft_reply",
        "Read a message and its thread, then write a reply for you to approve. It sends nothing.",
        DRAFT_REPLY_ARGS,
        prompts::draft_reply,
    )
    .titled("Draft a reply")
    .suggesting(prompts::suggest),
    Prompt::new(
        "waiting_on",
        "The messages you sent that nobody has answered yet.",
        WAITING_ON_ARGS,
        prompts::waiting_on,
    )
    .titled("Waiting on an answer")
    .suggesting(prompts::suggest),
];

// `described` is the line systemd shows; `instructing` and `asking_instructions` give what the model
// is told on connecting. They
// are different audiences, and each door says its own: a client that arrived at the admin door has no
// `search` to be advised about, and one at the mail door cannot set a password.
const DOORS: &[Door] = &[
    Door::asking(None, mail_tools)
        .described("imap MCP - reading, filing and sending mail, for an agent")
        .asking_instructions(mail_instructions)
        .prompts(PROMPTS),
    Door::new(Some("admin"), ADMIN_TOOLS)
        .described("imap MCP - the admin door, where a person sets up accounts and sweeps mail")
        .instructing(
            "Mail accounts, the spam lists, and the sweeps that delete in bulk. To set an account up: \
             `add_account` with the password, then `test_account`, which is the one call that \
             proves the host, the user name and the password work together. No tool here returns a \
             password. The three delete tools show what they would remove and delete nothing until \
             called again with `preview: false`. Show the person the preview and get a clear yes \
             before you pass `preview: false`; a plan they agreed to earlier is not that yes.",
        ),
];

struct Imap;

impl Mcp for Imap {
    const NAME: &'static str = "imap";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn doors() -> &'static [Door] {
        DOORS
    }

    /// The accounts and their settings, and never a connection. A page reads this on every load and
    /// subscribes to it, so a status that signed in would make a mail server that is down into a page
    /// that hangs.
    fn status() -> Value {
        let mut out = accounts::status();
        // Under the names `offer_tools` takes, so the Cockpit form's switches start at the truth.
        if let Some(switches) = offered::describe(offered::offered()).as_object() {
            for (key, value) in switches {
                out[key] = value.clone();
            }
        }
        // The two domain lists, so a person can read them without calling a tool.
        if let Ok(listed) = lists::load() {
            out["spam"] = json!(listed.spam);
            out["allowed"] = json!(listed.allowed);
        }
        out
    }
}

fn main() -> ! {
    mcp::run::<Imap>()
}
