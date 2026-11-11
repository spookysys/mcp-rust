//! What the admin door serves: where each client's history is, how to throw the index away, and the
//! archive.
//!
//! The first four tools are about this daemon's own files. They read a client's history only to
//! count what is at a path. The archive tools are the only ones that change a client's store; see
//! `crate::archive`.
//!
//! ```text
//! who          -> the four clients, where each is pointed, and what the index has from each
//! detect       -> look where each client usually keeps its history, and say what is there. Writes nothing
//! set_client   -> point one client at its store, however it was found
//! forget_index -> throw the search index away
//! set_archive  -> save where old conversations go and which ones go, and turn the archive on or off
//! plan_archive -> say what the archive would move now. Writes nothing
//! restore_chat -> copy one archived conversation back into its client's store
//! ```
//!
//! The Autodetect button on the page is [`detect`] and nothing else: it fills the four path boxes, a
//! person looks at what came back, and [`set_client`] is what saves. One write path, and a detector
//! that is safe to press because the worst it can do is guess.

use mcp::{Ctx, Out, Value, json};
use net::Stamp;

use crate::settings;
use crate::source::Client;

/// The four clients, their settings, and what the index holds from each.
pub fn who(_: &Ctx) -> Result<Out, String> {
    Ok(json!({ "clients": crate::clients_card() }).into())
}

/// Look for each client's history without writing anything.
///
/// With no `clients` named, all four are looked for. With some named, only those: the page sends the
/// ones whose checkbox was ticked, so pressing the button leaves the others alone.
pub fn detect(ctx: &Ctx) -> Result<Out, String> {
    let which = match ctx.args.get("clients") {
        Some(Value::Array(names)) => {
            let mut chosen = Vec::new();
            for name in names {
                let name = name
                    .as_str()
                    .ok_or_else(|| "every entry of `clients` must be a client name".to_owned())?;
                chosen.push(Client::named(name).ok_or_else(|| {
                    format!("`{name}` is not a client. The four are {}", names_of_all())
                })?);
            }
            chosen
        }
        Some(Value::Null) | None => Client::ALL.to_vec(),
        Some(_) => return Err("`clients` must be a list of client names".to_owned()),
    };
    if which.is_empty() {
        return Err("`clients` names nothing, so there is nothing to look for".to_owned());
    }

    let found: Vec<Value> = settings::detect(&which)
        .into_iter()
        .map(|finding| {
            let mut said = json!({
                "client": finding.client.name(),
                "label": finding.client.label(),
                "found": finding.path.is_some(),
                "sessions": finding.sessions,
                "what it looked at": finding.note,
            });
            if let Some(path) = finding.path {
                said["path"] = json!(path);
            }
            if let Some(last) = finding.last {
                said["newest"] = json!(net::tz::format(Stamp::from_unix(last)));
            }
            said
        })
        .collect();

    let missing: Vec<&str> = found
        .iter()
        .filter(|one| one["found"] == false)
        .filter_map(|one| one["client"].as_str())
        .collect();
    let mut out = json!({ "found": found });
    if !missing.is_empty() {
        out["note"] = json!(format!(
            "nothing was found for {}. The boxes for those are left as they were; set their paths by \
             hand if the history is somewhere unusual.",
            missing.join(", ")
        ));
    }
    Ok(out.into())
}

/// Point one client at its history.
pub fn set_client(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("client")?;
    let client = Client::named(name)
        .ok_or_else(|| format!("`{name}` is not a client. The four are {}", names_of_all()))?;
    if ctx.opt_str("path").is_none() && ctx.args.get("autodetect").is_none() {
        return Err(
            "give a `path`, or `autodetect`, or both; there is nothing else to change".to_owned(),
        );
    }
    let path = ctx.opt_str("path").map(str::to_owned);
    if let Some(path) = &path
        && path.trim().starts_with('~')
    {
        return Err(
            "a path starting with `~` is not one this daemon can open: it is a shell's shorthand \
             and nothing expands it here. Give the whole path, such as /home/you/.claude/projects"
                .to_owned(),
        );
    }
    let said = settings::set(
        client,
        path.as_deref(),
        ctx.args.get("autodetect").and_then(Value::as_bool),
    )?;
    mcp::changed(mcp::STATUS);
    Ok(said.into())
}

/// Throw the search index away, so that the next walk builds it again from the clients' own stores.
///
/// Refused while a read is running: see [`crate::work::forget_index`], which is where the rule lives,
/// because the lock a read claims is the one that has to be held across this.
pub fn forget_index(_: &Ctx) -> Result<Out, String> {
    let said = crate::work::forget_index()?;
    mcp::changed(mcp::STATUS);
    Ok(said.into())
}

/// The four names, for a sentence that has to name them.
fn names_of_all() -> String {
    Client::ALL
        .iter()
        .map(|c| c.name())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Save the archive settings.
pub fn set_archive(ctx: &Ctx) -> Result<Out, String> {
    let said = crate::archive::set(ctx.args)?;
    mcp::changed(mcp::STATUS);
    Ok(said.into())
}

/// What the archive would move now.
pub fn plan_archive(_: &Ctx) -> Result<Out, String> {
    Ok(crate::archive::plan_card()?.into())
}

/// Bring one archived conversation back into its client's store.
pub fn restore_chat(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("client")?;
    let client = Client::named(name)
        .ok_or_else(|| format!("`{name}` is not a client. The four are {}", names_of_all()))?;
    let said = crate::archive::restore(client, ctx.str("session")?)?;
    mcp::changed(mcp::STATUS);
    Ok(said.into())
}
