//! The slash commands a person picks, and the text each one hands to the model.
//!
//! A prompt is not a tool. A person chooses it, so it is worth writing only where the instruction is
//! long, the order of the calls matters, or a rule has to survive a long conversation. Each one here
//! spells out which tools to call and in what order, then says plainly what the model may not do.
//!
//! Two rules hold for every render function in this file. It never touches the network, so a prompt
//! opens instantly whether the mail servers answer or not, and it reads the clock so that "yesterday"
//! in the answer needs no guess. What the model needs from the server, the model fetches itself.

use mcp::{Ctx, Msg};
use net::Stamp;
use net::tz;

use crate::accounts;

/// The one argument that can be completed here.
///
/// Account names live in this machine's own state file, so offering them costs a file read. Folder
/// names live on the server and this backend mirrors nothing, so completing a folder would be a
/// round trip on every keystroke. The lib puts the name of the argument being typed in `argument`.
pub fn suggest(ctx: &Ctx, typed: &str) -> Vec<String> {
    if ctx.opt_str("argument") != Some("account") {
        return Vec::new();
    }
    let Ok(accounts) = accounts::all() else {
        return Vec::new();
    };
    let mut names: Vec<String> = accounts
        .iter()
        .flat_map(|account| [account.id.clone(), account.name.clone()])
        .filter(|name| name.starts_with(typed))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The clock, in the words the tools use, so a relative date needs no arithmetic from the model.
fn clock() -> String {
    let now = Stamp::now();
    let (zone, _) = tz::here(now);
    format!("It is {} here, in {zone}.", tz::format(now))
}

/// Names the account only when the person chose one, because most people have one.
fn on_account(ctx: &Ctx) -> String {
    match ctx.opt_str("account") {
        Some(account) => format!(" on the {account} account"),
        None => String::new(),
    }
}

/// Read the mail and sort it, and change nothing at all.
///
/// The four groups are the useful part. A model asked to "go through the unread mail" writes a
/// summary; asked for these groups it produces a list a person can act from.
pub fn triage(ctx: &Ctx) -> Result<Vec<Msg>, String> {
    let folder = ctx.opt_str("folder").unwrap_or("INBOX");
    let since = match ctx.opt_str("since") {
        Some(date) => format!("Take only what arrived on or after {date}. "),
        None => "Take what is unread. ".to_owned(),
    };

    Ok(vec![Msg::user(format!(
        "Triage the mail in {folder}{}. {}\n\n\
         {since}This is a report. Read what you need and change nothing.\n\n\
         1. Call `list_folders`. Match folders on the `role` field (\\Sent, \\Junk, \\Trash, \
         \\Archive, \\Drafts), never on the name, which differs by provider and by language.\n\
         2. Call `unread_count`, then `latest` or `search` for the summaries.\n\
         3. Call `read` only for the messages you cannot judge from the summary.\n\n\
         Then put every message in one of four groups: needs a reply from me; needs an action from \
         me but no reply; can wait; junk. Give one line each, with the sender, the subject and the \
         message id, so I can point at one. Say how many are in each group.\n\n\
         Do not send, reply, delete, move or flag anything. If something needs doing, name it and \
         stop there.",
        on_account(ctx),
        clock()
    ))])
}

/// Write a reply for a person to read, and send nothing.
///
/// The prompt exists for its last paragraph. `send`, `reply` and `forward` sit on this door, so the
/// only thing between a drafted answer and a sent one is what the model has been told.
pub fn draft_reply(ctx: &Ctx) -> Result<Vec<Msg>, String> {
    let message = ctx.str("message")?;
    let point = match ctx.opt_str("point") {
        Some(point) => format!("\n3. What I want to get across: {point}\n"),
        None => String::new(),
    };

    Ok(vec![Msg::user(format!(
        "Draft an answer to this message, for me to read: {message}. {}\n\n\
         1. If that looks like a Message-ID, call `find_by_message_id`. Otherwise `search` for it, \
         and say which message you settled on.\n\
         2. Call `find_thread`, then `read` enough of the thread to answer it properly.\
         {point}\n\
         Then write the draft in full, as text in your answer: who it goes to, the subject, and the \
         body. Show it to me before anything else happens.\n\n\
         Do not call `send`, `reply` or `forward`. My approving the wording is not my approval to \
         send it: those are two separate yeses and I have to give both. If I approve the wording and \
         ask you to keep it, use `save_draft` with `reply_to`, which sends nothing and keeps the \
         thread together.",
        clock()
    ))])
}

/// The messages a person sent that nobody answered.
///
/// A person cannot ask this of a mail client, and it is the one thing here that finds something they
/// did not already know. It reads the Sent folder and follows each thread.
pub fn waiting_on(ctx: &Ctx) -> Result<Vec<Msg>, String> {
    let days = ctx.opt_str("days").unwrap_or("14");

    Ok(vec![Msg::user(format!(
        "Find what I am waiting for an answer on{}. {}\n\n\
         1. Call `list_folders` and take the folder whose `role` is \\Sent.\n\
         2. Call `search` on it for what I sent in the last {days} days.\n\
         3. For each of those, call `find_thread` and see whether anybody wrote back after me.\n\n\
         Report only the ones nobody answered: who I wrote to, the subject, the date I sent it, how \
         many days ago that is, and the message id. Oldest first.\n\n\
         Leave out newsletters, receipts and anything automated. I am looking for people who owe me \
         an answer. Change nothing.",
        on_account(ctx),
        clock()
    ))])
}
