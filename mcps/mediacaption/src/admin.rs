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
    journal::info!(
        "update_kind kind={} fields={}",
        kind.name,
        touched.join(",")
    );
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

fn models_of(ctx: &Ctx, field: &str) -> Result<Option<Vec<String>>, String> {
    match ctx.args.get(field) {
        None => Ok(None),
        Some(value) => {
            let list = value
                .as_array()
                .ok_or_else(|| format!("`{field}` must be a list of model names"))?;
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
        models_of(ctx, "synchronous_models")?.unwrap_or_default(),
        models_of(ctx, "batch_models")?.unwrap_or_default(),
        ctx.opt_str("key"),
    )?;
    mcp::changed(mcp::STATUS);
    journal::info!("add_provider provider={name}");
    Ok(format!("added the provider `{}`", name.trim()).into())
}

/// Change a provider's URL, key, or model lists.
pub fn update_provider(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("provider")?;
    let emptied = settings::update_provider(
        name,
        ctx.opt_str("url"),
        models_of(ctx, "synchronous_models")?,
        models_of(ctx, "batch_models")?,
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
    // Whichever list the caller means to use it from: a model may be on one and not the other.
    let batch = ctx
        .args
        .get("batch")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let slot = if batch { "batch" } else { "synchronous" };
    let offered = settings::models_for(provider, slot);
    if !offered.iter().any(|m| m == model) {
        return Err(format!(
            "`{model}` is not in `{}`'s {slot} model list ({})",
            provider.provider,
            offered.join(", ")
        ));
    }
    let said = match work::probe(provider, model) {
        Ok(said) => said,
        Err(f) => return Err(format!("{}: {}", f.class, f.message)),
    };
    let answered = format!("{}/{model} answered: {said}", provider.provider);
    if !batch {
        return Ok(answered.into());
    }
    // The batch half is reported as its own sentence rather than as a failure: the model answered,
    // and a provider with no batch API is still perfectly good for `caption`.
    Ok(match work::probe_batch(provider) {
        Ok(()) => format!("{answered}\n\nIts batch API answered too, so `batch` can use it."),
        Err(f) => format!(
            "{answered}\n\nIts batch API did not answer ({}: {}), so this provider serves \
             `caption` but not `batch`.",
            f.class, f.message
        ),
    }
    .into())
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
        format!(
            "forgot {}/{sha256}; the next request does the work again",
            kind.name
        )
        .into()
    } else {
        format!("there was nothing under {}/{sha256}", kind.name).into()
    })
}
