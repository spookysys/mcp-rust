//! The admin tool handlers: what a person changes through the Cockpit page or by hand.
//!
//! Each handler validates through `settings` or `db` and answers with a sentence the page can show.
//! Every one that changes what the status card says pushes it afterwards, once its locks are gone.

use mcp::{Ctx, Out, Value, journal, json};

use crate::{db, prepare, settings, work};

/// Change some of one kind's settings or its prompt.
pub fn update_kind(ctx: &Ctx) -> Result<Out, String> {
    work::piggyback();
    let kind = prepare::find(ctx.str("kind")?)?;
    let touched = settings::update_kind(kind, ctx.args)?;
    mcp::changed(mcp::STATUS);
    journal::info!("update_kind kind={} fields={}", kind.name, touched.join(","));
    Ok(format!("changed {} of `{}`", touched.join(", "), kind.name).into())
}

/// Back to the shipped prompt and settings.
pub fn reset_kind(ctx: &Ctx) -> Result<Out, String> {
    let kind = prepare::find(ctx.str("kind")?)?;
    settings::reset_kind(kind)?;
    mcp::changed(mcp::STATUS);
    journal::info!("reset_kind kind={}", kind.name);
    Ok(format!("`{}` is back to the shipped prompt and settings", kind.name).into())
}

fn models_of(ctx: &Ctx) -> Result<Option<Vec<String>>, String> {
    match ctx.args.get("models") {
        None => Ok(None),
        Some(value) => {
            let list = value
                .as_array()
                .ok_or("`models` must be a list of model names")?;
            Ok(Some(
                list.iter()
                    .filter_map(|m| m.as_str().map(str::to_owned))
                    .collect(),
            ))
        }
    }
}

/// Add a provider: a name, a dialect, a base URL, its models, and the key for the keyring.
pub fn add_provider(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("provider")?;
    settings::add_provider(
        name,
        ctx.str("dialect")?,
        ctx.str("url")?,
        models_of(ctx)?.ok_or("`models` is required: a list of model names")?,
        ctx.opt_str("key"),
    )?;
    mcp::changed(mcp::STATUS);
    journal::info!("add_provider provider={name}");
    Ok(format!("added the provider `{}`", name.trim()).into())
}

/// Change a provider's URL, key, or model list.
pub fn update_provider(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("provider")?;
    let emptied = settings::update_provider(
        name,
        ctx.opt_str("url"),
        models_of(ctx)?,
        ctx.opt_str("key"),
    )?;
    mcp::changed(mcp::STATUS);
    journal::info!("update_provider provider={name}");
    let mut said = format!("changed the provider `{name}`");
    if !emptied.is_empty() {
        said.push_str(&format!(
            "; emptied the {} slot, whose model is no longer offered - choose again with `update_slot`",
            emptied.join(" and the ")
        ));
    }
    Ok(said.into())
}

/// One short text request to the provider, to prove the URL, the key, and the model name work
/// together, within 20 s. The answer or the failure class comes back as the reply.
pub fn test_provider(ctx: &Ctx) -> Result<Out, String> {
    let all = settings::all()?;
    let name = ctx.str("provider")?;
    let provider = settings::find_provider(&all, name)
        .ok_or_else(|| format!("there is no provider `{name}`"))?;
    let model = ctx.str("model")?;
    if !provider.models.iter().any(|m| m == model) {
        return Err(format!(
            "`{model}` is not in `{}`'s model list ({})",
            provider.provider,
            provider.models.join(", ")
        ));
    }
    match work::probe(provider, model) {
        Ok(said) => Ok(format!("{}/{model} answered: {said}", provider.provider).into()),
        Err(f) => Err(format!("{}: {}", f.class, f.message)),
    }
}

/// Remove a provider, unless it still has open batches nobody collected.
pub fn remove_provider(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("provider")?;
    let all = settings::all()?;
    let stored = settings::find_provider(&all, name)
        .ok_or_else(|| format!("there is no provider `{name}`"))?
        .provider
        .clone();
    let open = db::open_batches_of(&stored)?;
    if open > 0 {
        return Err(format!(
            "`{stored}` still has {open} open batch(es) holding paid answers; run `collect` and let them land first"
        ));
    }
    let keyring = settings::remove_provider(&stored)?;
    mcp::changed(mcp::STATUS);
    journal::info!("remove_provider provider={stored}");
    let mut said = format!("removed the provider `{stored}`");
    if let Some(reason) = keyring {
        said.push_str(&format!(
            "; its key may still be in the keyring, which could not be asked: {reason}"
        ));
    }
    Ok(said.into())
}

/// Point a slot at a provider and model.
pub fn update_slot(ctx: &Ctx) -> Result<Out, String> {
    let slot = ctx.str("slot")?;
    let provider = ctx.str("provider")?;
    let model = ctx.str("model")?;
    settings::update_slot(slot, provider, model)?;
    mcp::changed(mcp::STATUS);
    journal::info!("update_slot slot={slot} provider={provider} model={model}");
    Ok(format!("the `{slot}` slot now asks {provider}/{model}").into())
}

/// Choose how much the daemon writes to its journal.
pub fn set_journal(ctx: &Ctx) -> Result<Out, String> {
    let level = ctx.str("level")?;
    settings::set_journal(level)?;
    mcp::changed(mcp::STATUS);
    journal::info!("set_journal level={level}");
    Ok(format!("the journal now says `{level}`").into())
}

/// Start a poll of every open batch now, behind this answer, and say how many there are. What
/// the polls find lands on the status card, which the page watches.
pub fn collect(_: &Ctx) -> Result<Out, String> {
    let (providers, batches) = work::poll_everything()?;
    journal::info!("collect providers={providers} batches={batches}");
    Ok(json!({ "providers": providers, "batches": batches }).into())
}

/// A caption reply stays small (README, "What a reply contains"); a person reading this page wants
/// more, so this adds when the item was asked and answered, and which batch carried it, if any.
fn admin_facts(item: &mut Value, row: &db::Row) {
    item["name"] = json!(row.name);
    if let Some(asked) = &row.asked {
        item["asked"] = work::wire_time(asked);
    }
    if let Some(answered) = &row.answered {
        item["answered"] = work::wire_time(answered);
    }
    if let Some(batch) = &row.batch {
        item["batch"] = json!(batch);
    }
}

/// The items a person may want to act on: the batched, the failed, and the last finished one.
pub fn list_work(_: &Ctx) -> Result<Out, String> {
    work::piggyback();
    let mut out = json!({});
    for state in ["batched", "failed"] {
        let items: Vec<Value> = db::in_state(state)?
            .into_iter()
            .map(|mut row| {
                let (kind, sha256) = (row.kind.clone(), row.sha256.clone());
                let mut item = work::reply(Some(&mut row), &kind, &sha256, None);
                admin_facts(&mut item, &row);
                item
            })
            .collect();
        out[state] = json!(items);
    }
    if let Some(mut row) = db::last_done()? {
        let (kind, sha256) = (row.kind.clone(), row.sha256.clone());
        let mut item = work::reply(Some(&mut row), &kind, &sha256, None);
        admin_facts(&mut item, &row);
        out["done"] = json!([item]);
    } else {
        out["done"] = json!([]);
    }
    Ok(out.into())
}

/// Delete one item's row and parts, so the next request does the work again.
pub fn forget(ctx: &Ctx) -> Result<Out, String> {
    let kind = prepare::find(ctx.str("kind")?)?;
    let sha256 = ctx.str("sha256")?.trim().to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "`{sha256}` is not a SHA-256: 64 hex digits, as `sha256sum` prints"
        ));
    }
    let was_there = work::forget_item(ctx, kind, &sha256)?;
    mcp::changed(mcp::STATUS);
    journal::info!("forget kind={} sha256={sha256}", kind.name);
    Ok(if was_there {
        format!("forgot {}/{sha256}; the next request does the work again", kind.name).into()
    } else {
        format!("there was nothing under {}/{sha256}", kind.name).into()
    })
}
