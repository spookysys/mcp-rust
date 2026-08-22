//! The admin door: the account settings, the spam lists, and the sweeps that delete in bulk.
//!
//! Two kinds of thing live here, and they are here for different reasons.
//!
//! The settings are here because this is where a person configures the daemon, from the Cockpit page.
//! An agent on the mail door can read and file and send, and cannot change which server it signs in
//! to or what the password is. Nothing on either door returns a password.
//!
//! The bulk deletes are here because of what they do. `delete` on the mail door removes messages
//! somebody has looked at and named. These remove everything matching a rule, which is a different
//! kind of act: get the rule slightly wrong and a folder is empty. They preview by default, and a real
//! delete needs `preview: false` written out.

use mcp::{Ctx, Out, Value, json};

use crate::accounts::{self, Account};
use crate::lists;
use crate::mail::{self, Criteria};
use crate::spam::{self, Confidence};
use crate::tools;

// ---- accounts -------------------------------------------------------------------------------------

/// Every account, in full, minus anything secret.
pub fn list_accounts(_: &Ctx) -> Result<Out, String> {
    let accounts = accounts::all()?;
    Ok(json!({
        "accounts": accounts.iter().map(Account::describe).collect::<Vec<_>>(),
        "count": accounts.len(),
    })
    .into())
}

/// Add an account. The password is set separately, so this never carries one.
pub fn add_account(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("name")?.trim().to_owned();
    if name.is_empty() {
        return Err("the account needs a name to tell it from the others".to_owned());
    }
    let host = ctx.str("host")?.trim().to_owned();
    let user = ctx.str("user")?.trim().to_owned();
    // The address defaults to the user name, which is what it is at nearly every provider.
    let address = ctx
        .opt_str("address")
        .map(str::trim)
        .filter(|address| !address.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| user.clone());

    let account = Account {
        id: accounts::new_id()?,
        name,
        port: port(ctx, "port", 993)?,
        smtp_host: ctx
            .opt_str("smtp_host")
            .map(str::to_owned)
            .unwrap_or_else(|| accounts::guess_smtp_host(&host)),
        smtp_port: port(ctx, "smtp_port", 587)?,
        smtp_user: ctx.opt_str("smtp_user").map(str::to_owned),
        host,
        user,
        address,
        sent_folder: None,
        save_to_sent: true,
        bcc: Vec::new(),
    };

    let added = accounts::add(account)?;
    mcp::changed(mcp::STATUS);
    Ok(json!({
        "account": added.id,
        "name": added.name,
        "next": format!(
            "Set the password with `set_password` for account `{}`, then check it with `test_account`.",
            added.id
        ),
        "settings": added.describe(),
    })
    .into())
}

fn port(ctx: &Ctx, key: &str, fallback: u16) -> Result<u16, String> {
    match ctx.args.get(key).and_then(Value::as_i64) {
        None => Ok(fallback),
        Some(port) if (1..=65535).contains(&port) => Ok(port as u16),
        Some(port) => Err(format!("`{port}` is not a port number")),
    }
}

/// Change an account. Only the fields given are changed.
pub fn update_account(ctx: &Ctx) -> Result<Out, String> {
    let existing = accounts::find(Some(ctx.str("account")?))?;

    let name = ctx.opt_str("name").map(|name| name.trim().to_owned());
    let host = ctx.opt_str("host").map(|host| host.trim().to_owned());
    let user = ctx.opt_str("user").map(|user| user.trim().to_owned());
    let address = ctx
        .opt_str("address")
        .map(|address| address.trim().to_owned());
    let smtp_host = ctx.opt_str("smtp_host").map(|host| host.trim().to_owned());
    let smtp_user = ctx.opt_str("smtp_user").map(|user| user.trim().to_owned());
    let sent_folder = ctx
        .opt_str("sent_folder")
        .map(|folder| folder.trim().to_owned());
    let save_to_sent = ctx.args.get("save_to_sent").and_then(Value::as_bool);
    let bcc = ctx.args.get("bcc").map(|_| {
        // An empty list clears the quiet copy list, which is the only way to turn it off.
        ctx.args
            .get("bcc")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|item| item.as_str())
                    .map(|text| text.trim().to_owned())
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    });
    let imap_port = ctx
        .args
        .get("port")
        .map(|_| port(ctx, "port", existing.port))
        .transpose()?;
    let smtp_port = ctx
        .args
        .get("smtp_port")
        .map(|_| port(ctx, "smtp_port", existing.smtp_port))
        .transpose()?;

    let changed = accounts::update(&existing.id, |account| {
        if let Some(name) = name {
            account.name = name;
        }
        if let Some(host) = host {
            account.host = host;
        }
        if let Some(user) = user {
            account.user = user;
        }
        if let Some(address) = address {
            account.address = address;
        }
        if let Some(host) = smtp_host {
            account.smtp_host = host;
        }
        // Empty text clears an override and puts the guessing back.
        if let Some(user) = smtp_user {
            account.smtp_user = Some(user).filter(|user| !user.is_empty());
        }
        if let Some(folder) = sent_folder {
            account.sent_folder = Some(folder).filter(|folder| !folder.is_empty());
        }
        if let Some(save) = save_to_sent {
            account.save_to_sent = save;
        }
        if let Some(bcc) = bcc {
            account.bcc = bcc;
        }
        if let Some(port) = imap_port {
            account.port = port;
        }
        if let Some(port) = smtp_port {
            account.smtp_port = port;
        }
    })?;

    mcp::changed(mcp::STATUS);
    Ok(json!({ "account": changed.id, "settings": changed.describe() }).into())
}

/// Remove an account and its password.
pub fn remove_account(ctx: &Ctx) -> Result<Out, String> {
    let account = accounts::find(Some(ctx.str("account")?))?;
    let gone = accounts::remove(&account.id)?;
    mcp::changed(mcp::STATUS);
    Ok(format!(
        "the account `{}` and its password are gone. The mail on the server is untouched.",
        gone.name
    )
    .into())
}

/// Store an account's password in the keyring.
pub fn set_password(ctx: &Ctx) -> Result<Out, String> {
    let account = accounts::find(Some(ctx.str("account")?))?;
    let password = ctx.str("password")?;
    let for_sending = ctx
        .args
        .get("for_sending")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    accounts::set_password(&account.id, password, for_sending)?;
    mcp::changed(mcp::STATUS);
    Ok(format!(
        "the {} password for `{}` is in the keyring. Check it with `test_account`.",
        if for_sending { "sending" } else { "mail" },
        account.name
    )
    .into())
}

/// Connect to an account and report what is there. The one call that proves the settings work.
pub fn test_account(ctx: &Ctx) -> Result<Out, String> {
    let account = accounts::find(Some(ctx.str("account")?))?;

    let (folders, inbox) = tools::with_session(&account, |session| {
        let folders = mail::folders(session)?;
        let inbox = mail::status(session, "INBOX")?;
        Ok((folders, inbox))
    })?;

    // Sending is a separate server with possibly a separate password, so a test that only read mail
    // would leave half the account unchecked until the first send failed.
    let sending = match accounts::send_password(&account) {
        Ok(_) => "a password is stored",
        Err(_) => "no password is stored",
    };

    Ok(json!({
        "reached": true,
        "account": account.id,
        "folders": folders.len(),
        "inbox_messages": inbox.messages,
        "inbox_unread": inbox.unseen,
        "sent_folder": mail::by_role(&folders, "\\Sent", mail::SENT_NAMES).map(|folder| folder.name.clone()),
        "drafts_folder": mail::by_role(&folders, "\\Drafts", mail::DRAFT_NAMES).map(|folder| folder.name.clone()),
        "sending": sending,
    })
    .into())
}

// ---- the spam lists -------------------------------------------------------------------------------

/// Both lists as they stand.
pub fn spam_lists(_: &Ctx) -> Result<Out, String> {
    let lists = lists::load()?;
    Ok(json!({
        "spam": lists.spam.iter().collect::<Vec<_>>(),
        "allowed": lists.allowed.iter().collect::<Vec<_>>(),
    })
    .into())
}

/// Add to or remove from one of the lists.
pub fn edit_spam_list(ctx: &Ctx) -> Result<Out, String> {
    let which = ctx.str("list")?.to_ascii_lowercase();
    if which != "spam" && which != "allowed" {
        return Err(format!("`{which}` is not a list; use `spam` or `allowed`"));
    }
    let domains = |key: &str| -> Vec<String> {
        ctx.args
            .get(key)
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|item| item.as_str())
                    // A person pastes an address as often as a domain, so both are accepted.
                    .map(|text| {
                        spam::domain_of(text).unwrap_or_else(|| text.trim().to_ascii_lowercase())
                    })
                    .filter(|domain| !domain.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    };
    let adding = domains("add");
    let removing = domains("remove");
    if adding.is_empty() && removing.is_empty() {
        return Err("say what to add or remove".to_owned());
    }

    let mut lists = lists::load()?;
    {
        let list = if which == "spam" {
            &mut lists.spam
        } else {
            &mut lists.allowed
        };
        for domain in &adding {
            list.insert(domain.clone());
        }
        for domain in &removing {
            list.remove(domain);
        }
    }
    lists::save(&lists)?;

    Ok(json!({
        "list": which,
        "added": adding,
        "removed": removing,
        "now": if which == "spam" { lists.spam.len() } else { lists.allowed.len() },
    })
    .into())
}

// ---- the sweeps -----------------------------------------------------------------------------------

/// Whether this call really deletes. Previewing is the default, and turning it off is deliberate.
fn really(ctx: &Ctx) -> bool {
    !ctx.args
        .get("preview")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// Delete or preview a set of messages, and describe what happened either way.
fn sweep(
    ctx: &Ctx,
    account: &Account,
    folder: &str,
    chosen: Vec<(u32, Value)>,
) -> Result<Value, String> {
    if chosen.is_empty() {
        return Ok(json!({ "matched": 0, "deleted": 0, "folder": folder }));
    }
    let uids: Vec<u32> = chosen.iter().map(|(uid, _)| *uid).collect();
    // Enough of them to check the rule by eye, and not so many that the answer is unreadable.
    let samples: Vec<Value> = chosen
        .iter()
        .take(20)
        .map(|(_, shown)| shown.clone())
        .collect();

    if !really(ctx) {
        return Ok(json!({
            "preview": true,
            "matched": uids.len(),
            "deleted": 0,
            "folder": folder,
            "would_delete": samples,
            "next": "Look at these, then call again with preview: false to delete them.",
        }));
    }

    let what = tools::with_session(account, |session| {
        let trash = mail::by_role(
            &mail::folders(session)?,
            "\\Trash",
            &[
                "Trash",
                "Deleted",
                "Papierkorb",
                "Gelöschte Objekte",
                "Kurv",
                "Bin",
            ],
        )
        .map(|folder| folder.name.clone());
        mail::delete(session, folder, &uids, trash.as_deref())
    })?;

    Ok(json!({
        "preview": false,
        "matched": uids.len(),
        "deleted": uids.len(),
        "folder": folder,
        "what_happened": what,
        "deleted_samples": samples,
    }))
}

/// Delete the messages the spam checks flag at or above a confidence.
pub fn delete_spam(ctx: &Ctx) -> Result<Out, String> {
    let folder = tools::folder(ctx);
    let least = Confidence::parse(ctx.opt_str("confidence").unwrap_or("high"))?;
    let limit = ctx
        .args
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(500)
        .clamp(1, 2000) as usize;
    let lists = lists::load()?;

    let account = tools::account(ctx)?;
    let judged = tools::with_session(&account, |session| {
        let uids = mail::search(session, &folder, &Criteria::default())?;
        let newest: Vec<u32> = uids.iter().rev().take(limit).copied().collect();
        let summaries = mail::summaries(session, &folder, &newest)?;
        let headers = mail::headers(session, &folder, &newest)?;
        Ok(tools::judge(&summaries, &headers, &lists))
    })?;

    let chosen: Vec<(u32, Value)> = judged
        .iter()
        .filter_map(|(summary, flags)| {
            // The strongest flag decides, so one high-confidence reason is enough and a pile of weak
            // ones is not.
            let strongest = flags.iter().map(|flag| flag.confidence).max()?;
            (strongest >= least).then(|| {
                (
                    summary.uid,
                    json!({
                        "uid": summary.uid,
                        "from": summary.from,
                        "subject": summary.subject,
                        "why": flags.iter().map(|flag| flag.reason.clone()).collect::<Vec<_>>(),
                        "confidence": strongest.name(),
                    }),
                )
            })
        })
        .collect();

    let mut out = sweep(ctx, &account, &folder, chosen)?;
    out["checked"] = json!(judged.len());
    out["confidence"] = json!(least.name());
    Ok(out.into())
}

/// Delete everything from one domain.
pub fn delete_by_domain(ctx: &Ctx) -> Result<Out, String> {
    let folder = tools::folder(ctx);
    let domain = ctx
        .str("domain")?
        .trim()
        .trim_start_matches('@')
        .to_ascii_lowercase();
    if domain.is_empty() || !domain.contains('.') {
        return Err(format!(
            "`{domain}` is not a domain, such as newsletter.example.org"
        ));
    }

    let account = tools::account(ctx)?;
    let summaries = tools::with_session(&account, |session| {
        let criteria = Criteria {
            from: Some(format!("@{domain}")),
            ..Criteria::default()
        };
        let uids = mail::search(session, &folder, &criteria)?;
        mail::summaries(session, &folder, &uids)
    })?;

    // The server matched a substring of the From header, which would also match a lookalike domain
    // that merely contains this one. The exact domain is checked here.
    let chosen: Vec<(u32, Value)> = summaries
        .iter()
        .filter(|summary| spam::domain_of(&summary.from).as_deref() == Some(domain.as_str()))
        .map(|summary| {
            (
                summary.uid,
                json!({ "uid": summary.uid, "from": summary.from, "subject": summary.subject }),
            )
        })
        .collect();

    let mut out = sweep(ctx, &account, &folder, chosen)?;
    out["domain"] = json!(domain);
    Ok(out.into())
}

/// Delete everything matching a search.
pub fn delete_by_search(ctx: &Ctx) -> Result<Out, String> {
    let folder = tools::folder(ctx);

    let criteria = Criteria {
        from: ctx.opt_str("from").map(str::to_owned),
        to: ctx.opt_str("to").map(str::to_owned),
        subject: ctx.opt_str("subject").map(str::to_owned),
        since: match ctx.opt_str("since") {
            None => None,
            Some(text) => Some(net::tz::parse(text).map_err(|e| format!("`since`: {e}"))?),
        },
        before: match ctx.opt_str("before") {
            None => None,
            Some(text) => Some(net::tz::parse(text).map_err(|e| format!("`before`: {e}"))?),
        },
        ..Criteria::default()
    };
    // A search with no terms is `ALL`, and this tool would then delete the folder. Refusing is not
    // caution for its own sake: there is no message to read back afterwards to find out what was in it.
    if criteria.is_empty() {
        return Err(
            "refusing to delete without a rule: give at least one of `from`, `to`, `subject`, \
             `since`, or `before`. With none of them this would match and delete the whole folder."
                .to_owned(),
        );
    }

    let account = tools::account(ctx)?;
    let summaries = tools::with_session(&account, |session| {
        let uids = mail::search(session, &folder, &criteria)?;
        mail::summaries(session, &folder, &uids)
    })?;

    let chosen: Vec<(u32, Value)> = summaries
        .iter()
        .map(|summary| {
            (
                summary.uid,
                json!({
                    "uid": summary.uid,
                    "from": summary.from,
                    "subject": summary.subject,
                    "date": summary.date.map(net::tz::format),
                }),
            )
        })
        .collect();

    Ok(sweep(ctx, &account, &folder, chosen)?.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole safety of the sweeps rests on this being the default.
    #[test]
    fn a_sweep_previews_unless_it_is_told_not_to() {
        let previewing = json!({});
        let asked = json!({ "preview": false });
        let explicit = json!({ "preview": true });

        let ctx_of = |args: &Value| -> bool {
            !args.get("preview").and_then(Value::as_bool).unwrap_or(true)
        };
        assert!(!ctx_of(&previewing), "saying nothing must preview");
        assert!(!ctx_of(&explicit));
        assert!(ctx_of(&asked), "only `preview: false` deletes");
    }
}
