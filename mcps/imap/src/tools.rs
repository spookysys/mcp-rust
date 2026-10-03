//! The mail door: reading, searching, filing, and sending.
//!
//! Every one of these is a request to the server. Nothing is kept here, so a search sees mail that
//! arrived a second ago and a folder listing is never stale. The cost is that all of it needs the
//! network, which is why the status card is built from the account settings alone and never from a
//! connection.
//!
//! Two habits run through the file. A listing fetches headers with `PEEK`, so reading your inbox never
//! marks it read. And anything that names messages takes one UID or a list of them, so filing twenty
//! messages is one command to the server rather than twenty.

use mcp::{Ctx, Out, Value, json};
use net::Stamp;
use net::date::Date;
use net::tz;

use crate::accounts::{self, Account};
use crate::imap::Session;
use crate::mail::{self, Criteria, Folder, Summary};
use crate::markdown;
use crate::mime;
use crate::smtp::{self, Draft};
use crate::spam;

// ---- reading arguments ----------------------------------------------------------------------------

/// Which account a call is about.
///
/// Every tool reads its arguments before calling this. A caller that wrote a bad message number should
/// be told about the message number, not that no account is set up: the second is true, and it is not
/// the thing they got wrong.
pub fn account(ctx: &Ctx) -> Result<Account, String> {
    accounts::find(ctx.opt_str("account"))
}

/// Which folder, defaulting to the inbox.
pub fn folder(ctx: &Ctx) -> String {
    ctx.opt_str("folder")
        .map(str::to_owned)
        .unwrap_or_else(|| "INBOX".to_owned())
}

/// One UID or a list of them. Both spellings are accepted because a model asked to file one message
/// sends a number and asked to file twenty sends an array.
pub fn uids(ctx: &Ctx, key: &str) -> Result<Vec<u32>, String> {
    let found = match ctx.args.get(key) {
        Some(Value::Number(one)) => vec![one.as_u64().unwrap_or(0) as u32],
        Some(Value::Array(many)) => many
            .iter()
            .map(|item| {
                item.as_u64()
                    .map(|uid| uid as u32)
                    .ok_or_else(|| format!("`{item}` is not a message number"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => {
            return Err(format!(
                "`{key}` is required: one message number, or a list of them"
            ));
        }
    };
    if found.contains(&0) {
        return Err(format!(
            "`{key}` holds a message number of zero, which no message has"
        ));
    }
    if found.is_empty() {
        return Err(format!("`{key}` names no messages"));
    }
    Ok(found)
}

/// A whole-number argument, held between sensible bounds.
fn count(ctx: &Ctx, key: &str, fallback: i64, most: i64) -> usize {
    ctx.args
        .get(key)
        .and_then(Value::as_i64)
        .unwrap_or(fallback)
        .clamp(1, most) as usize
}

/// A list of strings, accepting one string as a list of one.
fn strings(ctx: &Ctx, key: &str) -> Vec<String> {
    match ctx.args.get(key) {
        Some(Value::String(one)) => one
            .split(',')
            .map(|piece| piece.trim().to_owned())
            .filter(|piece| !piece.is_empty())
            .collect(),
        Some(Value::Array(many)) => many
            .iter()
            .filter_map(|item| item.as_str())
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// Addresses from one argument: a string with commas between them, or an array. The string is split
/// on the commas outside quotes and angle brackets, so a display name written as
/// `"Paege, Manuela" <m@example.org>` stays one address.
fn addresses(ctx: &Ctx, key: &str) -> Vec<String> {
    match ctx.args.get(key) {
        Some(Value::String(one)) => mail::addresses(Some(one)),
        _ => strings(ctx, key),
    }
}

/// A date argument. A full timestamp is taken as the day it falls on here, because IMAP SEARCH
/// compares dates and nothing finer.
pub fn date(ctx: &Ctx, key: &str) -> Result<Option<Date>, String> {
    match ctx.opt_str(key) {
        None => Ok(None),
        Some(text) => tz::parse(text)
            .map(|when| Some(when.date()))
            .map_err(|e| format!("`{key}`: {e}. Write it as 2026-08-21.")),
    }
}

/// The search a call describes.
fn criteria(ctx: &Ctx) -> Result<Criteria, String> {
    Ok(Criteria {
        from: ctx.opt_str("from").map(str::to_owned),
        to: ctx.opt_str("to").map(str::to_owned),
        subject: ctx.opt_str("subject").map(str::to_owned),
        body: ctx.opt_str("body").map(str::to_owned),
        since: date(ctx, "since")?,
        before: date(ctx, "before")?,
        seen: ctx.args.get("read").and_then(Value::as_bool),
        flagged: ctx.args.get("flagged").and_then(Value::as_bool),
        keywords: strings(ctx, "keywords"),
        un_keywords: strings(ctx, "not_keywords"),
        header: None,
    })
}

// ---- shaping answers ------------------------------------------------------------------------------

/// One message in a listing.
fn summary_json(summary: &Summary, folder: Option<&str>) -> Value {
    let mut out = json!({
        "uid": summary.uid,
        "from": summary.from,
        "subject": summary.subject,
        "date": summary.date.map(tz::format),
        "read": summary.seen(),
        "size": summary.size,
    });
    if !summary.to.is_empty() {
        out["to"] = json!(summary.to);
    }
    let keywords = summary.keywords();
    if !keywords.is_empty() {
        // A colour label or a client's own tag lives here, and it is the reason a message can look
        // flagged in one client while carrying no `\Flagged`.
        out["keywords"] = json!(keywords);
    }
    if let Some(folder) = folder {
        out["folder"] = json!(folder);
    }
    if let Some(id) = &summary.message_id {
        out["message_id"] = json!(id);
    }
    out
}

/// Newest first, which is the order a person means by "the latest".
fn newest_first(summaries: &mut [Summary]) {
    summaries.sort_by(newer);
}

/// Orders `a` before `b` when `a` is newer: by date, then by UID, which a server hands out in order.
fn newer(a: &Summary, b: &Summary) -> std::cmp::Ordering {
    b.date
        .map(|stamp| stamp.unix())
        .cmp(&a.date.map(|stamp| stamp.unix()))
        .then(b.uid.cmp(&a.uid))
}

/// Render a message body in the format the caller asked for.
///
/// Markdown is the default because most mail is HTML, and HTML markup spends a model's context on
/// layout instead of on what the message says.
fn body_json(message: &mime::Message, format: &str, limit: usize) -> Value {
    let plain = message.plain();
    let html = message.html();

    let (kind, text) = match format {
        "text" => ("text", plain.clone().unwrap_or_default()),
        "html" => ("html", html.clone().unwrap_or_default()),
        // "auto" takes the plain text when there is enough of it to be the real message, and falls
        // back to converting the HTML. A one-line "your client cannot show this" plain part is what
        // this test is for.
        "auto" if plain.as_ref().is_some_and(|text| text.trim().len() > 200) => {
            ("text", plain.clone().unwrap_or_default())
        }
        _ => match &html {
            Some(html) => ("markdown", markdown::from_html(html)),
            None => ("text", plain.clone().unwrap_or_default()),
        },
    };

    let trimmed: String = text.chars().take(limit).collect();
    let cut = trimmed.chars().count() < text.chars().count();
    let mut out = json!({ "format": kind, "body": trimmed });
    if cut {
        out["truncated"] = json!(true);
        out["full_length"] = json!(text.chars().count());
    }
    out
}

/// The attachments of a message, as a list a caller can pass back to `save_attachment`.
fn attachments_json(message: &mime::Message) -> Vec<Value> {
    message
        .attachments()
        .iter()
        .map(|part| {
            json!({
                "filename": part.filename.clone().unwrap_or_else(|| "unnamed".to_owned()),
                "type": part.mime,
                "bytes": part.body.len(),
            })
        })
        .collect()
}

// ---- accounts and folders -------------------------------------------------------------------------

/// Which accounts are set up.
pub fn list_accounts(_: &Ctx) -> Result<Out, String> {
    let accounts = accounts::all()?;
    let now = Stamp::now();
    Ok(json!({
        // The clock, so a caller asked for "since yesterday" need not guess today's date or the zone.
        "now": tz::format(now),
        "timezone": tz::here(now).0,
        "accounts": accounts.iter().map(|account| json!({
            "account": account.id,
            "name": account.name,
            "address": account.address,
            // The addresses this account quietly copies on everything it sends. Visible here because
            // the model composing a message is the one that should know.
            "bcc": account.bcc,
        })).collect::<Vec<_>>(),
    })
    .into())
}

/// Every folder, with the role of each.
pub fn list_folders(ctx: &Ctx) -> Result<Out, String> {
    let account = account(ctx)?;
    let folders = accounts::with_account(&account, mail::folders)?;

    let now = Stamp::now();
    Ok(json!({
        "now": tz::format(now),
        "timezone": tz::here(now).0,
        "folders": folders.iter().map(|folder| json!({
            "folder": folder.name,
            // The role is what to sort by, not the name: the Sent folder is called something
            // different in every language a mailbox can be set up in.
            "role": folder.special_use,
            "can_hold_mail": folder.selectable,
            // How to spell a path below this folder: `Archive/2026` on one server, `Archive.2026` on
            // another.
            "separator": folder.delimiter,
        })).collect::<Vec<_>>(),
    })
    .into())
}

/// How many messages a folder holds, and how many are unread.
pub fn folder_status(ctx: &Ctx) -> Result<Out, String> {
    let folder = folder(ctx);
    let account = account(ctx)?;
    let (status, keywords) = accounts::with_account(&account, |session| {
        let status = mail::status(session, &folder)?;
        session.select(&folder)?;
        let keywords: Vec<String> = session
            .permanent_flags()
            .iter()
            .filter(|flag| !flag.starts_with('\\'))
            .cloned()
            .collect();
        Ok((status, keywords))
    })?;

    Ok(json!({
        "folder": folder,
        "messages": status.messages,
        "unread": status.unseen,
        "uid_next": status.uid_next,
        // What custom keywords this folder will keep. A `flags` call naming one that is not here is
        // one the server may quietly drop.
        "keywords": keywords,
    })
    .into())
}

/// Unread counts, per folder and in total.
pub fn unread_count(ctx: &Ctx) -> Result<Out, String> {
    let wanted = strings(ctx, "folders");

    let account = account(ctx)?;
    let counts = accounts::with_account(&account, |session| {
        let folders: Vec<String> = if wanted.is_empty() {
            mail::folders(session)?
                .into_iter()
                .filter(|folder| folder.selectable)
                .map(|folder| folder.name)
                .collect()
        } else {
            wanted.clone()
        };

        let mut counts = Vec::new();
        for name in folders {
            // A folder that cannot be opened - permissions, or one that vanished mid-listing - is
            // reported as such rather than failing the whole count.
            match mail::status(session, &name) {
                Ok(status) => counts.push((name, status.unseen, None)),
                Err(e) => counts.push((name, 0, Some(e))),
            }
        }
        Ok(counts)
    })?;

    let total: u32 = counts.iter().map(|(_, unread, _)| unread).sum();
    Ok(json!({
        "unread": total,
        "folders": counts.iter()
            .filter(|(_, unread, problem)| *unread > 0 || problem.is_some())
            .map(|(name, unread, problem)| {
                let mut out = json!({ "folder": name, "unread": unread });
                if let Some(problem) = problem {
                    out["problem"] = json!(problem);
                }
                out
            })
            .collect::<Vec<_>>(),
    })
    .into())
}

/// Make a folder.
pub fn create_folder(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("folder")?.to_owned();
    let account = account(ctx)?;
    let made = accounts::with_account(&account, |session| mail::create(session, &name))?;
    Ok(if made {
        format!("made the folder `{name}`").into()
    } else {
        format!("the folder `{name}` was already there").into()
    })
}

// ---- finding and reading --------------------------------------------------------------------------

/// Search one folder, or every folder.
pub fn search(ctx: &Ctx) -> Result<Out, String> {
    let criteria = criteria(ctx)?;
    let limit = count(ctx, "limit", 50, 500);
    let everywhere = ctx
        .args
        .get("all_folders")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let one_folder = folder(ctx);

    let account = account(ctx)?;
    let (mut found, matched, searched, refused) = accounts::with_account(&account, |session| {
        let folders: Vec<String> = if everywhere {
            worth_searching(&mail::folders(session)?, ctx)
        } else {
            vec![one_folder.clone()]
        };

        let mut found: Vec<(String, Summary)> = Vec::new();
        let mut matched = 0usize;
        let mut searched = Vec::new();
        let mut refused = Vec::new();
        for name in folders {
            let uids = match mail::search(session, &name, &criteria) {
                Ok(uids) => uids,
                // A folder that will not open is named rather than swallowed, so an answer of "none"
                // is never ambiguous about whether it really looked.
                Err(e) => {
                    refused.push(json!({ "folder": name, "problem": e }));
                    continue;
                }
            };
            searched.push(name.clone());
            matched += uids.len();
            // The newest are at the end of what the server returns, so the tail is what to fetch when
            // there are more matches than the caller wants.
            let wanted: Vec<u32> = uids.iter().rev().take(limit).copied().collect();
            for summary in mail::summaries(session, &name, &wanted)? {
                found.push((name.clone(), summary));
            }
        }
        Ok((found, matched, searched, refused))
    })?;

    // A summary keeps the folder it came from. A UID names a message only within its folder, so two
    // folders can each hold UID 7, and a map from UID to folder would label one of them wrongly.
    found.sort_by(|(_, a), (_, b)| newer(a, b));
    let mut out = json!({
        "messages": found.iter().take(limit).map(|(folder, summary)| {
            summary_json(summary, everywhere.then_some(folder.as_str()))
        }).collect::<Vec<_>>(),
        // How many the server matched, which is more than were fetched when a folder has more than
        // `limit` of them.
        "found": matched,
    });
    if everywhere {
        out["searched"] = json!(searched);
    }
    if !refused.is_empty() {
        out["could_not_search"] = json!(refused);
    }
    Ok(out.into())
}

/// The folders a search across everything should look in.
///
/// Trash, Junk and Drafts are left out by default: they are full of things you deleted, things somebody
/// else sent you once, and things you never sent, and including them turns most searches into noise.
fn worth_searching(folders: &[Folder], ctx: &Ctx) -> Vec<String> {
    let include = |key: &str| ctx.args.get(key).and_then(Value::as_bool).unwrap_or(false);
    let trash = include("include_trash");
    let junk = include("include_junk");
    let drafts = include("include_drafts");

    folders
        .iter()
        .filter(|folder| folder.selectable)
        .filter(|folder| match folder.special_use.as_deref() {
            Some("\\Trash") => trash,
            Some("\\Junk") => junk,
            Some("\\Drafts") => drafts,
            _ => true,
        })
        .map(|folder| folder.name.clone())
        .collect()
}

/// The newest messages in a folder.
pub fn latest(ctx: &Ctx) -> Result<Out, String> {
    let folder = folder(ctx);
    let wanted = count(ctx, "count", 10, 200);

    let account = account(ctx)?;
    let mut summaries = accounts::with_account(&account, |session| {
        let uids = mail::search(session, &folder, &Criteria::default())?;
        let newest: Vec<u32> = uids.iter().rev().take(wanted).copied().collect();
        mail::summaries(session, &folder, &newest)
    })?;
    newest_first(&mut summaries);

    Ok(json!({
        "folder": folder,
        "messages": summaries.iter().map(|summary| summary_json(summary, None)).collect::<Vec<_>>(),
    })
    .into())
}

/// One whole message.
pub fn read(ctx: &Ctx) -> Result<Out, String> {
    let folder = folder(ctx);
    let uid = ctx.i64("uid")? as u32;
    let format = ctx
        .opt_str("format")
        .unwrap_or("markdown")
        .to_ascii_lowercase();
    let limit = count(ctx, "max_length", 10_000, 1_000_000);
    let want_headers = ctx
        .args
        .get("headers")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let account = account(ctx)?;
    let raw = accounts::with_account(&account, |session| mail::raw(session, &folder, uid))?;
    let message = mime::parse(&raw);
    let headers = &message.headers;

    let mut out = json!({
        "uid": uid,
        "folder": folder,
        "from": headers.text("from").unwrap_or_default(),
        "to": mail::addresses(headers.get("to")),
        "cc": mail::addresses(headers.get("cc")),
        "subject": headers.text("subject").unwrap_or_default(),
        "date": headers.get("date").and_then(|d| net::date::parse_rfc5322(d).ok()).map(tz::format),
        "message_id": headers.get("message-id").map(mail::bare_id),
        "attachments": attachments_json(&message),
    });
    let body = body_json(&message, &format, limit);
    for (key, value) in body.as_object().expect("an object") {
        out[key] = value.clone();
    }
    if want_headers {
        out["raw_headers"] = json!(
            headers
                .each()
                .map(|(name, value)| json!({ "name": name, "value": value }))
                .collect::<Vec<_>>()
        );
    }
    Ok(out.into())
}

/// Write one attachment to a file and return its path.
///
/// A path rather than the bytes: the daemon and whoever called it are the same person on the same
/// machine, so a base64 copy of a ten-megabyte PDF through the model's context buys nothing.
pub fn save_attachment(ctx: &Ctx) -> Result<Out, String> {
    let folder = folder(ctx);
    let uid = ctx.i64("uid")? as u32;
    let wanted = ctx.str("filename")?.to_owned();

    let directory = match ctx.opt_str("directory") {
        Some(given) => {
            let path = std::path::PathBuf::from(given);
            if !path.is_absolute() {
                return Err(format!(
                    "`directory` must be an absolute path, and `{given}` is not. This daemon's own \
                     working directory is not the one you are in."
                ));
            }
            path
        }
        None => default_directory()?,
    };

    let account = account(ctx)?;
    let raw = accounts::with_account(&account, |session| mail::raw(session, &folder, uid))?;
    let message = mime::parse(&raw);
    let part = message
        .attachments()
        .into_iter()
        .find(|part| {
            part.filename.as_deref() == Some(wanted.as_str())
                || part.content_id.as_deref() == Some(wanted.as_str())
        })
        .ok_or_else(|| {
            let have: Vec<String> = message
                .attachments()
                .iter()
                .filter_map(|part| part.filename.clone())
                .collect();
            format!(
                "message {uid} has no attachment called `{wanted}`. It has: {}",
                if have.is_empty() {
                    "none".to_owned()
                } else {
                    have.join(", ")
                }
            )
        })?;

    // The filename comes from the sender, so it is reduced to a plain name. One holding `../` would
    // otherwise write outside the directory the caller chose.
    let name = safe_filename(part.filename.as_deref().unwrap_or(&wanted));
    std::fs::create_dir_all(&directory)
        .map_err(|e| format!("cannot make {}: {e}", directory.display()))?;
    let path = directory.join(&name);
    std::fs::write(&path, &part.body)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;

    Ok(json!({
        "path": path.display().to_string(),
        "filename": name,
        "type": part.mime,
        "bytes": part.body.len(),
    })
    .into())
}

/// Where an attachment goes when the caller names no directory.
fn default_directory() -> Result<std::path::PathBuf, String> {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .ok_or("HOME is not set, so there is nowhere to put the file")?;
    Ok(std::path::PathBuf::from(home).join("Downloads/mail"))
}

/// A sender-supplied filename reduced to something safe to write.
fn safe_filename(given: &str) -> String {
    let base = given.rsplit(['/', '\\']).next().unwrap_or(given).trim();
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || c == '/' || c == '\\' {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim_start_matches('.').trim();
    if cleaned.is_empty() {
        "attachment".to_owned()
    } else {
        cleaned.to_owned()
    }
}

// ---- changing what is there -----------------------------------------------------------------------

/// Add and remove flags on one or many messages.
pub fn flags(ctx: &Ctx) -> Result<Out, String> {
    let folder = folder(ctx);
    let uids = uids(ctx, "uid")?;
    let add = strings(ctx, "add");
    let remove = strings(ctx, "remove");
    if add.is_empty() && remove.is_empty() {
        return Err("say what to add or remove, such as add: [\"\\\\Seen\"]".to_owned());
    }

    let account = account(ctx)?;
    accounts::with_account(&account, |session| {
        mail::set_flags(session, &folder, &uids, &add, &remove)
    })?;
    Ok(json!({
        "changed": uids.len(),
        "added": add,
        "removed": remove,
        "folder": folder,
    })
    .into())
}

/// Move messages to another folder.
pub fn move_messages(ctx: &Ctx) -> Result<Out, String> {
    let folder = folder(ctx);
    let uids = uids(ctx, "uid")?;
    let target = ctx.str("to")?.to_owned();
    let make_it = ctx
        .args
        .get("create")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let account = account(ctx)?;
    let made = accounts::with_account(&account, |session| {
        let made = if make_it {
            mail::create(session, &target)?
        } else {
            false
        };
        mail::move_to(session, &folder, &uids, &target)?;
        Ok(made)
    })?;

    Ok(json!({
        "moved": uids.len(),
        "from": folder,
        "to": target,
        "made_the_folder": made,
    })
    .into())
}

/// Delete messages: to the trash if there is one.
pub fn delete(ctx: &Ctx) -> Result<Out, String> {
    let folder = folder(ctx);
    let uids = uids(ctx, "uid")?;

    let account = account(ctx)?;
    let what = accounts::with_account(&account, |session| {
        let trash = mail::trash(session)?;
        mail::delete(session, &folder, &uids, trash.as_deref())
    })?;

    Ok(json!({ "deleted": uids.len(), "folder": folder, "what_happened": what }).into())
}

// ---- sending --------------------------------------------------------------------------------------

/// The files the `attachments` argument names, read from this machine.
///
/// A path and not the bytes, for the reason `save_attachment` gives. The path must be absolute
/// because this daemon's working directory is not the caller's. One string is one path, and it is
/// not split on commas, because a file name can hold one.
fn files(ctx: &Ctx) -> Result<Vec<smtp::Attachment>, String> {
    let given: Vec<&str> = match ctx.args.get("attachments") {
        Some(Value::String(one)) => vec![one.as_str()],
        Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    given
        .into_iter()
        .map(|given| {
            let path = std::path::Path::new(given);
            if !path.is_absolute() {
                return Err(format!(
                    "`{given}` in `attachments` is not an absolute path. This daemon's own working \
                     directory is not the one you are in."
                ));
            }
            let filename = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .ok_or_else(|| format!("{given} names no file"))?;
            let bytes = std::fs::read(path).map_err(|e| format!("cannot read {given}: {e}"))?;
            Ok(smtp::Attachment {
                mime: net::media::type_of(&filename).to_owned(),
                filename,
                bytes,
            })
        })
        .collect()
}

/// Build the common parts of an outgoing message from the arguments.
fn draft_from(ctx: &Ctx, account: &Account) -> Result<Draft, String> {
    let mut bcc = addresses(ctx, "bcc");
    // The account's own quiet copy list, merged with whatever this call asked for.
    for address in &account.bcc {
        if !bcc.iter().any(|have| have.eq_ignore_ascii_case(address)) {
            bcc.push(address.clone());
        }
    }
    Ok(Draft {
        from: if account.name.is_empty() {
            account.address.clone()
        } else {
            format!("{} <{}>", account.name, account.address)
        },
        to: addresses(ctx, "to"),
        cc: addresses(ctx, "cc"),
        bcc,
        subject: ctx.opt_str("subject").unwrap_or_default().to_owned(),
        text: ctx.opt_str("text").map(str::to_owned),
        html: ctx.opt_str("html").map(str::to_owned),
        attachments: files(ctx)?,
        ..Draft::default()
    })
}

/// Send a message, and keep a copy in the Sent folder.
fn deliver(account: &Account, draft: &Draft) -> Result<Value, String> {
    let (message_id, bytes) = smtp::compose(draft)?;
    let password = accounts::send_password(account)?;
    smtp::send(
        &account.smtp_host,
        account.smtp_port,
        account.smtp_login(),
        &password,
        &account.address,
        &draft.recipients(),
        &bytes,
    )?;

    // The message is gone by this point. Failing to file a copy is worth reporting and is not worth
    // failing the call over: nothing can unsend it.
    let mut out = json!({ "sent": true, "message_id": message_id, "to": draft.recipients() });
    if !draft.attachments.is_empty() {
        out["attachments"] = json!(draft.attachments.len());
    }
    if !account.save_to_sent {
        out["copy_in_sent"] = json!(false);
        return Ok(out);
    }
    match file_in_sent(account, &bytes) {
        Ok(folder) => {
            out["copy_in_sent"] = json!(true);
            out["sent_folder"] = json!(folder);
        }
        Err(e) => {
            out["copy_in_sent"] = json!(false);
            out["problem"] = json!(format!(
                "the message was sent, but no copy could be filed: {e}"
            ));
        }
    }
    Ok(out)
}

/// Put a copy of a sent message in the Sent folder, and say which folder that was.
fn file_in_sent(account: &Account, message: &[u8]) -> Result<String, String> {
    accounts::with_account(account, |session| {
        let folder = match &account.sent_folder {
            Some(named) => named.clone(),
            None => mail::by_role(&mail::folders(session)?, "\\Sent", mail::SENT_NAMES)
                .map(|folder| folder.name.clone())
                .ok_or(
                    "this server advertises no Sent folder and none of the usual names matched. Set \
                     `sent_folder` on the account from the Mail page.",
                )?,
        };
        mail::append(session, &folder, &["\\Seen"], message)?;
        Ok(folder)
    })
}

/// Write and send a new message.
pub fn send(ctx: &Ctx) -> Result<Out, String> {
    if ctx.opt_str("subject").unwrap_or_default().trim().is_empty() {
        return Err("the message has no subject".to_owned());
    }
    let account = account(ctx)?;
    let draft = draft_from(ctx, &account)?;
    if draft.to.is_empty() && draft.cc.is_empty() && draft.bcc.is_empty() {
        return Err("the message names nobody to send it to".to_owned());
    }
    Ok(deliver(&account, &draft)?.into())
}

/// The message an argument names, and the account it is in.
///
/// The arguments are read before the account is looked up, so a caller that wrote a bad message
/// number hears about the number and not about the account.
fn message_named(ctx: &Ctx, key: &str) -> Result<(Account, mime::Message), String> {
    let uid = ctx.i64(key)? as u32;
    let folder = folder(ctx);
    let account = account(ctx)?;
    let raw = accounts::with_account(&account, |session| mail::raw(session, &folder, uid))?;
    Ok((account, mime::parse(&raw)))
}

/// An answer to `original`, shaped as a mail client shapes one: `Re:` in front of the subject, the
/// threading headers that keep the conversation together, and the sender as the recipient unless
/// the call names somebody else.
fn answering(ctx: &Ctx, account: &Account, original: &mime::Message) -> Result<Draft, String> {
    let headers = &original.headers;
    let to_all = ctx
        .args
        .get("all")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let subject = headers.text("subject").unwrap_or_default();
    let subject = if subject.to_ascii_lowercase().starts_with("re:") {
        subject
    } else {
        format!("Re: {subject}")
    };

    // Reply-To is what the sender asked replies to go to, and it wins over From. A `to` given in
    // the call wins over both: it is the recipient the person approved.
    let mut to = addresses(ctx, "to");
    if to.is_empty() {
        to.push(
            headers
                .text("reply-to")
                .filter(|text| !text.trim().is_empty())
                .or_else(|| headers.text("from"))
                .unwrap_or_default(),
        );
    }
    if to_all {
        // Everybody on the original, minus ourselves: otherwise every reply-all puts a copy of our own
        // message back in our inbox.
        let ours = mail::bare_address(&account.address);
        let mut seen: Vec<String> = to.iter().map(|one| mail::bare_address(one)).collect();
        seen.push(ours);
        for address in mail::addresses(headers.get("to"))
            .into_iter()
            .chain(mail::addresses(headers.get("cc")))
        {
            let bare = mail::bare_address(&address);
            if !bare.is_empty() && !seen.contains(&bare) {
                seen.push(bare);
                to.push(address);
            }
        }
    }

    let parent = headers.get("message-id").map(mail::bare_id);
    let mut references: Vec<String> = headers
        .get("references")
        .map(|chain| chain.split_whitespace().map(mail::bare_id).collect())
        .unwrap_or_default();
    if let Some(parent) = &parent {
        references.push(parent.clone());
    }

    Ok(Draft {
        to,
        subject,
        in_reply_to: parent,
        references,
        ..draft_from(ctx, account)?
    })
}

/// `original` passed on: quoted below whatever the call wrote, with `Fwd:` in front of its subject
/// and its attachments along. A forwarded invoice without its PDF is not the message the person
/// asked to pass on. The files the call attaches come after the original's.
fn passing_on(ctx: &Ctx, account: &Account, original: &mime::Message) -> Result<Draft, String> {
    let headers = &original.headers;

    let subject = headers.text("subject").unwrap_or_default();
    let subject = if subject.to_ascii_lowercase().starts_with("fwd:") {
        subject
    } else {
        format!("Fwd: {subject}")
    };

    let quoted = format!(
        "\n\n---------- Forwarded message ----------\nFrom: {}\nDate: {}\nSubject: {}\nTo: {}\n\n{}",
        headers.text("from").unwrap_or_default(),
        headers.get("date").unwrap_or_default(),
        headers.text("subject").unwrap_or_default(),
        mail::addresses(headers.get("to")).join(", "),
        original
            .plain()
            .or_else(|| original.html().map(|html| markdown::from_html(&html)))
            .unwrap_or_default(),
    );

    let mut draft = Draft {
        subject,
        ..draft_from(ctx, account)?
    };
    let added = std::mem::take(&mut draft.attachments);
    draft.attachments = original
        .attachments()
        .into_iter()
        .map(|part| smtp::Attachment {
            filename: part
                .filename
                .clone()
                .unwrap_or_else(|| "attachment".to_owned()),
            mime: part.mime.clone(),
            bytes: part.body.clone(),
        })
        .chain(added)
        .collect();
    draft.text = Some(format!("{}{quoted}", draft.text.unwrap_or_default()));
    // The forwarded message is quoted as text, so an HTML body from the arguments would show the note
    // and lose the quote.
    draft.html = None;
    Ok(draft)
}

/// Reply to a message, keeping the thread together.
pub fn reply(ctx: &Ctx) -> Result<Out, String> {
    let (account, original) = message_named(ctx, "uid")?;
    let draft = answering(ctx, &account, &original)?;
    Ok(deliver(&account, &draft)?.into())
}

/// Pass a message on to somebody else.
pub fn forward(ctx: &Ctx) -> Result<Out, String> {
    let (account, original) = message_named(ctx, "uid")?;
    let draft = passing_on(ctx, &account, &original)?;
    if draft.to.is_empty() {
        return Err("the message names nobody to forward it to".to_owned());
    }
    Ok(deliver(&account, &draft)?.into())
}

/// Write a message and keep it, without sending it.
///
/// The draft is a fresh message, or an answer to the message `reply_to` names, or a forward of the
/// one `forward` names. The last two are built by the same code as `reply` and `forward`, so what
/// is kept is exactly what would have been sent.
pub fn save_draft(ctx: &Ctx) -> Result<Out, String> {
    let (account, draft) = match (ctx.args.get("reply_to"), ctx.args.get("forward")) {
        (Some(_), Some(_)) => {
            return Err(
                "a draft answers a message or passes one on, not both: give `reply_to` or `forward`"
                    .to_owned(),
            );
        }
        (Some(_), None) => {
            let (account, original) = message_named(ctx, "reply_to")?;
            let draft = answering(ctx, &account, &original)?;
            (account, draft)
        }
        (None, Some(_)) => {
            let (account, original) = message_named(ctx, "forward")?;
            let draft = passing_on(ctx, &account, &original)?;
            (account, draft)
        }
        (None, None) => {
            let account = account(ctx)?;
            let draft = draft_from(ctx, &account)?;
            (account, draft)
        }
    };
    let (_, bytes) = smtp::compose(&draft)?;
    let named = ctx.opt_str("keep_in").map(str::to_owned);

    let folder = accounts::with_account(&account, |session| {
        let folder = match &named {
            Some(named) => named.clone(),
            None => mail::by_role(&mail::folders(session)?, "\\Drafts", mail::DRAFT_NAMES)
                .map(|folder| folder.name.clone())
                .ok_or(
                    "this server advertises no Drafts folder and none of the usual names matched. \
                     Pass `keep_in` to say where to put it.",
                )?,
        };
        mail::append(session, &folder, &["\\Draft", "\\Seen"], &bytes)?;
        Ok(folder)
    })?;

    let mut out = json!({ "saved": true, "folder": folder });
    if !draft.attachments.is_empty() {
        out["attachments"] = json!(draft.attachments.len());
    }
    Ok(out.into())
}

// ---- threads --------------------------------------------------------------------------------------

/// The other messages in one message's conversation.
pub fn find_thread(ctx: &Ctx) -> Result<Out, String> {
    let folder = folder(ctx);
    let uid = ctx.i64("uid")? as u32;
    let searching = ctx
        .opt_str("search_folder")
        .map(str::to_owned)
        .unwrap_or_else(|| folder.clone());
    let limit = count(ctx, "limit", 50, 200);

    let account = account(ctx)?;
    let (mut summaries, id) = accounts::with_account(&account, |session| {
        let raw = mail::raw(session, &folder, uid)?;
        let headers = mime::parse(&raw).headers;
        let id = headers
            .get("message-id")
            .map(mail::bare_id)
            .ok_or("that message has no Message-ID, so nothing can be linked to it")?;

        // Two searches rather than one: IMAP can OR them, but two round trips is simpler than getting
        // prefix notation right for a rarely used shape, and the results are merged anyway.
        let mut uids: Vec<u32> = Vec::new();
        for header in ["References", "In-Reply-To"] {
            let criteria = Criteria {
                header: Some((header.to_owned(), format!("<{id}>"))),
                ..Criteria::default()
            };
            uids.extend(mail::search(session, &searching, &criteria)?);
        }
        // Whatever this message is itself a reply to belongs to the conversation too.
        if let Some(parent) = headers.get("in-reply-to").map(mail::bare_id) {
            let criteria = Criteria {
                header: Some(("Message-ID".to_owned(), format!("<{parent}>"))),
                ..Criteria::default()
            };
            uids.extend(mail::search(session, &searching, &criteria)?);
        }
        uids.sort_unstable();
        uids.dedup();
        uids.retain(|found| !(*found == uid && searching == folder));
        // The newest UIDs are the highest, and a reply that arrived after the rest was filed is the
        // one this tool exists to find, so the tail is what is kept.
        if uids.len() > limit {
            uids.drain(..uids.len() - limit);
        }

        Ok((mail::summaries(session, &searching, &uids)?, id))
    })?;
    newest_first(&mut summaries);

    Ok(json!({
        "message_id": id,
        "folder": searching,
        "messages": summaries.iter().map(|summary| summary_json(summary, None)).collect::<Vec<_>>(),
    })
    .into())
}

/// Find a message by its Message-ID, wherever it has been filed.
///
/// A UID belongs to one folder, so a message that was archived after somebody noted its UID cannot be
/// found by that UID any more. Its Message-ID never changes.
pub fn find_by_message_id(ctx: &Ctx) -> Result<Out, String> {
    let id = mail::bare_id(ctx.str("message_id")?);
    let named = strings(ctx, "folders");

    let account = account(ctx)?;
    let found = accounts::with_account(&account, |session| {
        let folders: Vec<String> = if named.is_empty() {
            let all = mail::folders(session)?;
            // The inbox and the everything-folder first, because that is where a message usually is.
            let mut order: Vec<String> = Vec::new();
            if let Some(everything) = mail::by_role(&all, "\\All", &[]) {
                order.push(everything.name.clone());
            }
            order.push("INBOX".to_owned());
            let rest: Vec<String> = all
                .iter()
                .filter(|folder| folder.selectable && !order.contains(&folder.name))
                .map(|folder| folder.name.clone())
                .collect();
            order.extend(rest);
            order
        } else {
            named.clone()
        };

        let criteria = Criteria {
            header: Some(("Message-ID".to_owned(), format!("<{id}>"))),
            ..Criteria::default()
        };
        for name in folders {
            let Ok(uids) = mail::search(session, &name, &criteria) else {
                continue;
            };
            if uids.is_empty() {
                continue;
            }
            // The server matched a substring, so the exact identifier is checked here.
            for summary in mail::summaries(session, &name, &uids)? {
                if summary.message_id.as_deref() == Some(id.as_str()) {
                    return Ok(Some((name, summary)));
                }
            }
        }
        Ok(None)
    })?;

    match found {
        Some((folder, summary)) => Ok(json!({
            "found": true,
            "folder": folder,
            "message": summary_json(&summary, Some(&folder)),
        })
        .into()),
        None => Ok(json!({ "found": false, "message_id": id }).into()),
    }
}

// ---- looking for spam -----------------------------------------------------------------------------

/// Check a folder for spam, and say why for each message.
pub fn check_spam(ctx: &Ctx) -> Result<Out, String> {
    let folder = folder(ctx);
    let limit = count(ctx, "limit", 100, 500);
    let read_headers = ctx
        .args
        .get("check_headers")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let criteria = criteria(ctx)?;
    let lists = crate::lists::load()?;

    let account = account(ctx)?;
    let judged = accounts::with_account(&account, |session| {
        let uids = mail::search(session, &folder, &criteria)?;
        let newest: Vec<u32> = uids.iter().rev().take(limit).copied().collect();
        let summaries = mail::summaries(session, &folder, &newest)?;
        let headers = if read_headers {
            mail::headers(session, &folder, &newest)?
        } else {
            Vec::new()
        };
        Ok(judge(&summaries, &headers, &lists))
    })?;

    let flagged: Vec<&(Summary, Vec<spam::Flag>)> = judged
        .iter()
        .filter(|(_, flags)| !flags.is_empty())
        .collect();

    Ok(json!({
        "checked": judged.len(),
        "suspect": flagged.len(),
        "messages": flagged.iter().map(|(summary, flags)| {
            let mut out = summary_json(summary, None);
            out["why"] = json!(flags.iter().map(|flag| json!({
                "found_in": flag.source,
                "reason": flag.reason,
                "confidence": flag.confidence.name(),
            })).collect::<Vec<_>>());
            out
        }).collect::<Vec<_>>(),
    })
    .into())
}

/// Run both kinds of check over a batch of messages.
pub fn judge(
    summaries: &[Summary],
    headers: &[(u32, mime::Headers)],
    lists: &spam::Lists,
) -> Vec<(Summary, Vec<spam::Flag>)> {
    summaries
        .iter()
        .map(|summary| {
            // The allow list wins over every other check, so an allowed sender gets no flag at all.
            if lists.allows(&summary.from) {
                return (summary.clone(), Vec::new());
            }
            let mut flags: Vec<spam::Flag> = spam::check_sender(&summary.from, lists)
                .into_iter()
                .collect();
            if let Some((_, headers)) = headers.iter().find(|(uid, _)| *uid == summary.uid) {
                flags.extend(spam::check_headers(headers, &summary.from));
            }
            (summary.clone(), flags)
        })
        .collect()
}

/// Who is sending you the most mail, which is how you find a newsletter worth stopping.
pub fn domain_stats(ctx: &Ctx) -> Result<Out, String> {
    let folder = folder(ctx);
    let limit = count(ctx, "limit", 500, 2000);
    let least = count(ctx, "at_least", 2, 1000) as u32;
    let lists = crate::lists::load()?;

    let account = account(ctx)?;
    let summaries = accounts::with_account(&account, |session| {
        let uids = mail::search(session, &folder, &Criteria::default())?;
        let newest: Vec<u32> = uids.iter().rev().take(limit).copied().collect();
        mail::summaries(session, &folder, &newest)
    })?;

    let mut counted: std::collections::BTreeMap<String, (u32, String)> =
        std::collections::BTreeMap::new();
    for summary in &summaries {
        let domain = spam::domain_of(&summary.from).unwrap_or_else(|| "unknown".to_owned());
        let entry = counted
            .entry(domain)
            .or_insert((0, summary.subject.clone()));
        entry.0 += 1;
    }

    let mut rows: Vec<(String, u32, String)> = counted
        .into_iter()
        .filter(|(_, (count, _))| *count >= least)
        .map(|(domain, (count, example))| (domain, count, example))
        .collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    Ok(json!({
        "folder": folder,
        "looked_at": summaries.len(),
        "domains": rows.iter().map(|(domain, count, example)| json!({
            "domain": domain,
            "messages": count,
            "example_subject": example,
            "on_your_spam_list": lists.spam.contains(domain),
            "on_your_allow_list": lists.allowed.contains(domain),
        })).collect::<Vec<_>>(),
    })
    .into())
}

/// The connection this backend keeps to a server, for the tools that need one directly.
pub fn with_session<T>(
    account: &Account,
    work: impl FnOnce(&mut Session) -> Result<T, String>,
) -> Result<T, String> {
    accounts::with_account(account, work)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(uid: u32, from: &str) -> Summary {
        Summary {
            uid,
            from: from.to_owned(),
            to: Vec::new(),
            cc: Vec::new(),
            subject: String::new(),
            date: None,
            message_id: None,
            flags: Vec::new(),
            size: 0,
        }
    }

    /// The allow list wins over the header checks too. A sender a person allowed may fail DMARC, or
    /// send through a mass-mailing tool, and a sweep still leaves their mail alone.
    #[test]
    fn an_allowed_sender_gets_no_flag_from_its_headers_either() {
        let mut lists = spam::Lists::default();
        lists.allowed.insert("firma.de".to_owned());
        let headers = mime::parse(
            b"From: ann@firma.de\r\nAuthentication-Results: mx; dmarc=fail\r\nX-Mailer: PHPMailer\r\n\r\n",
        )
        .headers;
        let judged = judge(&[summary(7, "ann@firma.de")], &[(7, headers)], &lists);
        assert!(judged[0].1.is_empty(), "{:?}", judged[0].1);
    }

    /// A filename comes from the sender, so it must not be able to name a file elsewhere.
    #[test]
    fn a_sender_supplied_filename_cannot_escape_the_directory() {
        assert_eq!(safe_filename("../../.bashrc"), "bashrc");
        assert_eq!(safe_filename("/etc/passwd"), "passwd");
        assert_eq!(safe_filename("..\\..\\windows\\system32"), "system32");
        assert_eq!(safe_filename(""), "attachment");
        assert_eq!(safe_filename("..."), "attachment");
        // An ordinary name, including one with spaces and an umlaut, is untouched.
        assert_eq!(
            safe_filename("Rechnung Grüße 2026.pdf"),
            "Rechnung Grüße 2026.pdf"
        );
    }

    #[test]
    fn newest_first_puts_the_newest_first_and_is_stable_without_dates() {
        let at = |iso: Option<&str>, uid: u32| Summary {
            date: iso.map(|iso| tz::parse(iso).expect("a date").instant()),
            ..summary(uid, "")
        };
        let mut summaries = vec![
            at(Some("2026-01-01T00:00:00Z"), 1),
            at(Some("2026-08-01T00:00:00Z"), 2),
            at(None, 3),
            at(None, 4),
        ];
        newest_first(&mut summaries);
        assert_eq!(
            summaries.iter().map(|s| s.uid).collect::<Vec<_>>(),
            [2, 1, 4, 3],
            "newest first, then undated by message number"
        );
    }

    /// Markdown is the default because most mail is HTML, and the plain part is often a stub.
    #[test]
    fn the_body_format_picks_what_the_caller_asked_for() {
        let message = mime::parse(
            b"Content-Type: multipart/alternative; boundary=B\r\n\r\n\
--B\r\nContent-Type: text/plain\r\n\r\nplease view in HTML\r\n\
--B\r\nContent-Type: text/html\r\n\r\n<p>The <b>real</b> message</p>\r\n--B--\r\n",
        );

        let markdown = body_json(&message, "markdown", 1000);
        assert_eq!(markdown["format"], "markdown");
        assert_eq!(markdown["body"], "The **real** message");

        assert_eq!(
            body_json(&message, "text", 1000)["body"],
            "please view in HTML"
        );
        assert_eq!(body_json(&message, "html", 1000)["format"], "html");

        // `auto` prefers the plain part only when there is enough of it to be the real message.
        assert_eq!(body_json(&message, "auto", 1000)["format"], "markdown");
    }

    #[test]
    fn a_long_body_is_cut_and_says_so() {
        let message = mime::parse(b"Content-Type: text/plain\r\n\r\nabcdefghij");
        let cut = body_json(&message, "text", 4);
        assert_eq!(cut["body"], "abcd");
        assert_eq!(cut["truncated"], true);
        assert_eq!(cut["full_length"], 10);

        let whole = body_json(&message, "text", 100);
        assert_eq!(
            whole.get("truncated"),
            None,
            "an uncut body says nothing about truncation"
        );
    }

    /// The body limit counts characters, so a cut never lands inside a multi-byte character.
    #[test]
    fn cutting_a_body_never_splits_a_character() {
        let message = mime::parse("Content-Type: text/plain\r\n\r\nGrüße Grüße".as_bytes());
        let cut = body_json(&message, "text", 4);
        assert_eq!(cut["body"], "Grüß");
    }
}
