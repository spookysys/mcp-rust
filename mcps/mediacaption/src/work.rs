//! The flow of one item: naming it, hashing it, reading its row, and building its reply.
//!
//! The bare-door tools live here. Each one reads the table through `db`, and what it says back
//! follows the reply rules of the README: every item carries `kind`, `sha256`, the echoed `path`,
//! `state`, and `needs_original`, and the state adds its own fields. The claims, the reservations,
//! and the model calls arrive with the later steps of the build; what is here already holds the
//! rules that need no network: a hit answers from the table, a read is never gated on anything,
//! and parts past their 72 hours are deleted by whoever reads the row next.

use std::path::{Path, PathBuf};

use mcp::{Ctx, Out, Value, journal, json, xdg};
use net::tz;

use crate::{db, prepare, settings};

/// A list call takes at most this many items: a request line is capped at 1 MiB by the lib, and a
/// longer list is refused by name rather than truncated by the transport.
pub const MAX_ITEMS: usize = 1000;

/// Where one item's parts live.
pub fn parts_dir(kind: &str, sha256: &str) -> Result<PathBuf, String> {
    Ok(xdg::data("mediacaption")?
        .join("parts")
        .join(format!("{sha256}-{kind}")))
}

/// A stored UTC time, written for the wire: this machine's wall clock with its offset.
fn wire_time(stored: &str) -> Value {
    match tz::parse(stored) {
        Ok(when) => json!(tz::format(when)),
        Err(_) => json!(stored),
    }
}

/// One item as a request names it: the kind, and a path, a hash, or both.
pub struct Named {
    pub kind: &'static prepare::Kind,
    pub path: Option<String>,
    pub sha256: Option<String>,
}

/// Read one item from `value`. `takes_path` says whether this tool starts from files; the tools
/// that only address what the daemon holds require the hash.
pub fn named(value: &Value, takes_path: bool) -> Result<Named, String> {
    let kind = prepare::find(
        value
            .get("kind")
            .and_then(Value::as_str)
            .ok_or("every item needs a `kind`")?,
    )?;
    let path = value
        .get("path")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|_| takes_path);
    let sha256 = match value.get("sha256").and_then(Value::as_str) {
        Some(text) => {
            let text = text.trim().to_ascii_lowercase();
            if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!(
                    "`{text}` is not a SHA-256: 64 hex digits, as `sha256sum` prints"
                ));
            }
            Some(text)
        }
        None => None,
    };
    if path.is_none() && sha256.is_none() {
        return Err(if takes_path {
            "every item needs a `path`, a `sha256`, or both".to_owned()
        } else {
            "every item needs a `sha256`; the `caption` or `batch` reply carries it".to_owned()
        });
    }
    Ok(Named {
        kind,
        path,
        sha256,
    })
}

/// The items of a list call, or a refusal naming what is wrong with the list as a whole.
pub fn items_of(ctx: &Ctx, takes_path: bool) -> Result<Vec<(Named, Result<(), String>)>, String> {
    let list = ctx
        .args
        .get("items")
        .and_then(Value::as_array)
        .ok_or("`items` is required and must be a list")?;
    if list.is_empty() {
        return Err("`items` is empty".to_owned());
    }
    if list.len() > MAX_ITEMS {
        return Err(format!(
            "{} items is more than the {MAX_ITEMS} one call may carry; split the list",
            list.len()
        ));
    }
    // A bad item does not stop the list: it is carried along with its refusal, and comes back
    // `failed` in place, so the reply stays in step with the request.
    Ok(list
        .iter()
        .map(|value| match named(value, takes_path) {
            Ok(named) => (named, Ok(())),
            Err(e) => (
                Named {
                    kind: prepare::KINDS.first().expect("kinds exist"),
                    path: value.get("path").and_then(Value::as_str).map(str::to_owned),
                    sha256: None,
                },
                Err(e),
            ),
        })
        .collect())
}

/// Check the path and hash the file. The checks are by name: a relative path, a directory, or an
/// unreadable file each gets its own message, because "cannot open" helps nobody pick the fault.
pub fn hash_file(path: &str, stop: impl Fn() -> bool) -> Result<String, String> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err(format!("`{path}` is not an absolute path"));
    }
    let meta =
        std::fs::metadata(p).map_err(|e| format!("cannot read `{path}`: {e}"))?;
    if !meta.is_file() {
        return Err(format!("`{path}` is not a regular file"));
    }
    let file = std::fs::File::open(p).map_err(|e| format!("cannot open `{path}`: {e}"))?;
    net::hash::sha256(std::io::BufReader::new(file), stop)
        .map_err(|e| format!("cannot hash `{path}`: {e}"))
}

/// Whether the parts of `row` are still on disk, carrying out the 72-hour rule on the way: parts
/// past `expires`, and a directory that is gone while the row says otherwise, are settled now, by
/// this reader, because no timer will.
pub fn parts_present(row: &mut db::Row) -> bool {
    let Some(expires) = row.expires.clone() else {
        return false;
    };
    let dir = match parts_dir(&row.kind, &row.sha256) {
        Ok(dir) => dir,
        Err(_) => return false,
    };
    if expires <= db::now() {
        let _ = std::fs::remove_dir_all(&dir);
        let _ = db::parts_gone(&row.kind, &row.sha256);
        journal::info!(
            "parts expired kind={} sha256={}",
            row.kind, row.sha256
        );
        row.expires = None;
        return false;
    }
    if !dir.is_dir() {
        let _ = db::parts_gone(&row.kind, &row.sha256);
        row.expires = None;
        return false;
    }
    true
}

/// Build the reply for one item from its row, echoing the path the request gave.
pub fn reply(row: Option<&mut db::Row>, kind: &str, sha256: &str, path: Option<&str>) -> Value {
    let mut out = json!({ "kind": kind, "sha256": sha256 });
    if let Some(path) = path {
        out["path"] = json!(path);
    }
    let Some(row) = row else {
        out["state"] = json!("missing");
        out["needs_original"] = json!(true);
        return out;
    };
    let parts = parts_present(row);
    match row.state.as_str() {
        "done" => {
            out["state"] = json!("done");
            out["needs_original"] = json!(false);
            if let Some(caption) = &row.caption {
                out["caption"] = json!(caption);
            }
            if let Some(model) = &row.model {
                out["model"] = json!(model);
            }
        }
        "batched" => {
            out["state"] = json!("batched");
            out["needs_original"] = json!(!parts);
            if let Some(asked) = &row.asked {
                out["since"] = wire_time(asked);
            }
            if parts {
                if let Some(expires) = &row.expires {
                    out["expires"] = wire_time(expires);
                }
            }
        }
        "failed" => {
            out["state"] = json!("failed");
            out["needs_original"] = json!(!parts);
            for (key, value) in [("class", &row.class), ("step", &row.step), ("error", &row.error)]
            {
                if let Some(value) = value {
                    out[key] = json!(value);
                }
            }
            if parts {
                if let Some(expires) = &row.expires {
                    out["expires"] = wire_time(expires);
                }
            }
        }
        // A `prepared` row whose call is gone reads as a stopped call. The registry of live batch
        // calls arrives with the batching step; until then every reservation on disk is dead.
        _ => {
            out["state"] = json!("failed");
            out["needs_original"] = json!(!parts);
            out["class"] = json!("transient");
            out["step"] = json!("submit");
            out["error"] = json!("the call that prepared it ended before sending");
            if parts {
                if let Some(expires) = &row.expires {
                    out["expires"] = wire_time(expires);
                }
            }
        }
    }
    out
}

/// An item that failed before it had a row: a bad entry in a list, or an unreadable file. The
/// reply echoes what the request said, `path` alone when there is no hash to name.
fn refused(named: &Named, step: &str, error: String) -> Value {
    let mut out = json!({
        "state": "failed", "needs_original": true,
        "class": "rejected", "step": step, "error": error,
    });
    out["kind"] = json!(named.kind.name);
    if let Some(sha256) = &named.sha256 {
        out["sha256"] = json!(sha256);
    }
    if let Some(path) = &named.path {
        out["path"] = json!(path);
    }
    out
}

/// Count the states in a finished item list, for the reply's tail.
fn counted(items: Vec<Value>) -> Value {
    let mut out = json!({ "done": 0, "batched": 0, "missing": 0, "failed": 0 });
    let mut working = 0;
    for item in &items {
        match item["state"].as_str() {
            Some("working") => working += 1,
            Some(state) => {
                let n = out[state].as_i64().unwrap_or(0);
                out[state] = json!(n + 1);
            }
            None => {}
        }
    }
    if working > 0 {
        out["working"] = json!(working);
    }
    out["items"] = json!(items);
    out
}

/// Prepare `path` into the item's parts directory and write the `prepared` row. A `Fault` is
/// recorded on the row and handed back; a broken table is the call's error.
pub fn prepare_parts(
    kind: &'static prepare::Kind,
    sha256: &str,
    path: &str,
) -> Result<Option<(String, String)>, String> {
    let name = Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned());
    let all = settings::all()?;
    let mut problems = Vec::new();
    let effective = settings::effective(kind, &all, &mut problems);
    let dir = parts_dir(kind.name, sha256)?;
    journal::debug!("prepare kind={} sha256={sha256} path={path}", kind.name);
    let began = std::time::Instant::now();
    match prepare::prepare(kind, Path::new(path), &effective.values, &dir) {
        Ok(parts) => {
            let mut chosen = json!({});
            for (field, value) in &effective.values {
                chosen[*field] = json!(value);
            }
            let described: Vec<Value> = parts.iter().map(prepare::Part::describe).collect();
            let expires = db::insert_prepared(
                kind.name,
                sha256,
                &name,
                &effective.prompt,
                &chosen.to_string(),
                &json!(described).to_string(),
            )?;
            journal::info!(
                "prepared kind={} sha256={sha256} parts={} ms={} expires={expires}",
                kind.name,
                parts.len(),
                began.elapsed().as_millis()
            );
            Ok(None)
        }
        Err(fault) => {
            let (class, error) = match fault {
                prepare::Fault::Rejected(e) => ("rejected", e),
                prepare::Fault::Blocked(e) => ("blocked", e),
            };
            db::record_failure(kind.name, sha256, &name, "prepare", class, &error)?;
            journal::info!(
                "prepare failed kind={} sha256={sha256} class={class} error={error}",
                kind.name
            );
            Ok(Some((class.to_owned(), error)))
        }
    }
}

/// What stops the model being asked today: the dialects arrive with the next step of the build.
/// Until they land, an item that would be asked fails at its step with the slot's own error when
/// no slot is filled, which is the honest half of the flow.
fn not_yet() -> String {
    "this build cannot reach a model yet; the dialects arrive in a later commit".to_owned()
}

// ---- the bare-door tools ---------------------------------------------------------------------------

/// The five kinds, their settings in force, their prompts, and the tables a setting must come from.
pub fn list_kinds(_: &Ctx) -> Result<Out, String> {
    let all = settings::all()?;
    let mut problems = Vec::new();
    let kinds: Vec<Value> = prepare::KINDS
        .iter()
        .map(|kind| {
            let effective = settings::effective(kind, &all, &mut problems);
            let mut out = json!({ "kind": kind.name, "takes": kind.takes });
            for (field, value) in &effective.values {
                out[*field] = json!(value);
            }
            out["prompt"] = json!(effective.prompt);
            if !effective.changed.is_empty() {
                out["changed"] = json!(effective.changed);
            }
            out
        })
        .collect();
    Ok(json!({
        "kinds": kinds,
        "sample_rates": prepare::MP3_RATES,
        "bitrates_at_or_below_24000": prepare::LOW_BITRATES,
        "bitrates_above_24000": prepare::HIGH_BITRATES,
    })
    .into())
}

/// The state of each named item, from the table, at once.
pub fn lookup(ctx: &Ctx) -> Result<Out, String> {
    let items = items_of(ctx, false)?;
    let mut replies = Vec::new();
    for (named, well) in items {
        if let Err(e) = well {
            replies.push(refused(&named, "hash", e));
            continue;
        }
        let sha256 = named.sha256.as_deref().expect("lookup items carry a hash");
        let mut row = db::item(named.kind.name, sha256)?;
        replies.push(reply(row.as_mut(), named.kind.name, sha256, None));
    }
    Ok(counted(replies).into())
}

/// Everything recorded about each item: the record behind the caption, for a caller that wants
/// more than the caption.
pub fn inspect(ctx: &Ctx) -> Result<Out, String> {
    let items = items_of(ctx, false)?;
    let mut replies = Vec::new();
    for (named, well) in items {
        if let Err(e) = well {
            replies.push(refused(&named, "hash", e));
            continue;
        }
        let sha256 = named.sha256.as_deref().expect("inspect items carry a hash");
        let Some(row) = db::item(named.kind.name, sha256)? else {
            replies.push(json!({
                "kind": named.kind.name, "sha256": sha256, "state": "missing",
            }));
            continue;
        };
        let mut out = json!({ "kind": row.kind, "sha256": row.sha256, "state": row.state });
        // The JSON columns go back out as JSON, the text ones as text, the times as wall clocks.
        for (key, value) in [
            ("settings", &row.settings),
            ("parts", &row.parts),
            ("request", &row.request),
            ("response", &row.response),
        ] {
            if let Some(text) = value {
                out[key] = mcp::serde_json::from_str(text).unwrap_or_else(|_| json!(text));
            }
        }
        for (key, value) in [
            ("name", &Some(row.name.clone())),
            ("prompt", &row.prompt),
            ("provider", &row.provider),
            ("dialect", &row.dialect),
            ("model", &row.model),
            ("model_version", &row.model_version),
            ("caption", &row.caption),
            ("class", &row.class),
            ("step", &row.step),
            ("error", &row.error),
            ("batch", &row.batch),
        ] {
            if let Some(value) = value {
                out[key] = json!(value);
            }
        }
        for (key, value) in [("asked", &row.asked), ("answered", &row.answered)] {
            if let Some(time) = value {
                out[key] = wire_time(time);
            }
        }
        replies.push(out);
    }
    Ok(json!({ "items": replies }).into())
}

/// Drop the kept parts now; with `drop_caption`, the row and its caption too.
pub fn discard(ctx: &Ctx) -> Result<Out, String> {
    let drop_caption = ctx
        .args
        .get("drop_caption")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let items = items_of(ctx, false)?;
    let mut replies = Vec::new();
    for (named, well) in items {
        if let Err(e) = well {
            replies.push(refused(&named, "hash", e));
            continue;
        }
        let sha256 = named.sha256.as_deref().expect("discard items carry a hash");
        let kind = named.kind.name;
        if let Ok(dir) = parts_dir(kind, sha256) {
            let _ = std::fs::remove_dir_all(dir);
        }
        if drop_caption {
            db::delete_item(kind, sha256)?;
            journal::info!("discard kind={kind} sha256={sha256} caption dropped");
        } else if db::item(kind, sha256)?.is_some() {
            db::parts_gone(kind, sha256)?;
            journal::info!("discard kind={kind} sha256={sha256} parts dropped");
        }
        let mut row = db::item(kind, sha256)?;
        replies.push(reply(row.as_mut(), kind, sha256, None));
    }
    mcp::changed(mcp::STATUS);
    Ok(counted(replies).into())
}

/// One item, now. The model call itself arrives with the dialect step of the build; what is here
/// already answers hits, refuses bad requests, and reports what a person must act on.
pub fn caption(ctx: &Ctx) -> Result<Out, String> {
    let named = named(ctx.args, true)?;
    let kind = named.kind.name;

    // A hash is trusted for a hit: the row is looked up before any file is opened.
    if let Some(sha256) = &named.sha256 {
        let mut row = db::item(kind, sha256)?;
        if row.as_ref().is_some_and(|r| r.state == "done") {
            journal::info!("caption kind={kind} sha256={sha256} hit");
            return Ok(reply(row.as_mut(), kind, sha256, named.path.as_deref()).into());
        }
        if named.path.is_none() {
            // By hash alone: with kept parts the item could be asked from them; with nothing, the
            // row as it is tells the client what to do next.
            let held = row.as_mut().map(|r| parts_present(r)).unwrap_or(false);
            if !held {
                return Ok(reply(row.as_mut(), kind, sha256, None).into());
            }
            return match settings::slot("now") {
                Err(e) => {
                    db::record_failure(kind, sha256, "", "ask", "blocked", &e)?;
                    let mut row = db::item(kind, sha256)?;
                    Ok(reply(row.as_mut(), kind, sha256, None).into())
                }
                Ok(_) => Err(not_yet()),
            };
        }
    }
    let path = named.path.as_deref().expect("checked above");
    let computed = hash_file(path, || ctx.cancelled())?;
    if let Some(given) = &named.sha256 {
        if *given != computed {
            return Err(format!(
                "the file at {path} hashes to {computed}, not {given}: the wrong file, or it changed"
            ));
        }
    }
    let mut row = db::item(kind, &computed)?;
    if row.as_ref().is_some_and(|r| r.state == "done") {
        journal::info!("caption kind={kind} sha256={computed} hit");
        return Ok(reply(row.as_mut(), kind, &computed, Some(path)).into());
    }

    // Prepare, unless the kept parts are still here. Then ask - and a slot nobody filled is the
    // person's to fix, recorded at step `ask` with the parts kept, so the retry is by hash.
    let held = row.as_mut().map(|r| parts_present(r)).unwrap_or(false);
    if !held && prepare_parts(named.kind, &computed, path)?.is_some() {
        let mut row = db::item(kind, &computed)?;
        mcp::changed(mcp::STATUS);
        return Ok(reply(row.as_mut(), kind, &computed, Some(path)).into());
    }
    match settings::slot("now") {
        Err(e) => {
            journal::info!("caption kind={kind} sha256={computed} blocked at ask: no slot");
            db::record_failure(kind, &computed, "", "ask", "blocked", &e)?;
            mcp::changed(mcp::STATUS);
            let mut row = db::item(kind, &computed)?;
            Ok(reply(row.as_mut(), kind, &computed, Some(path)).into())
        }
        Ok(_) => Err(not_yet()),
    }
}

/// Many items toward the batch model. The submission itself arrives with the dialect step; what is
/// here already answers hits and names what a person must fix.
pub fn batch(ctx: &Ctx) -> Result<Out, String> {
    let items = items_of(ctx, true)?;
    let mut replies = Vec::new();
    for (named, well) in items {
        if let Err(e) = well {
            replies.push(refused(&named, "hash", e));
            continue;
        }
        let kind = named.kind.name;
        // Resolve the hash: given, or computed from the file; an unreadable file fails this item
        // and the call goes on with the others.
        let (sha256, hashed) = match (&named.sha256, &named.path) {
            (Some(sha256), _) => (sha256.clone(), false),
            (None, Some(path)) => match hash_file(path, || ctx.cancelled()) {
                Ok(computed) => (computed, true),
                Err(e) => {
                    replies.push(refused(&named, "hash", e));
                    continue;
                }
            },
            (None, None) => unreachable!("named() requires one of the two"),
        };
        if hashed {
            // nothing: the computed hash is authoritative
        } else if let Some(path) = &named.path {
            match hash_file(path, || ctx.cancelled()) {
                Ok(computed) if computed != sha256 => {
                    replies.push(refused(
                        &named,
                        "hash",
                        format!(
                            "the file at {path} hashes to {computed}, not {sha256}: the wrong file, or it changed"
                        ),
                    ));
                    continue;
                }
                _ => {}
            }
        }
        let mut row = db::item(kind, &sha256)?;
        match row.as_ref().map(|r| r.state.as_str()) {
            Some("done") | Some("batched") => {
                replies.push(reply(row.as_mut(), kind, &sha256, named.path.as_deref()));
                continue;
            }
            _ => {}
        }
        let mut held = row.as_mut().map(|r| parts_present(r)).unwrap_or(false);
        if named.path.is_none() && !held {
            // By hash alone: submitted only when the daemon holds the parts.
            replies.push(reply(row.as_mut(), kind, &sha256, None));
            continue;
        }
        if !held {
            let path = named.path.as_deref().expect("held or a path");
            if prepare_parts(named.kind, &sha256, path)?.is_some() {
                let mut row = db::item(kind, &sha256)?;
                replies.push(reply(row.as_mut(), kind, &sha256, Some(path)));
                continue;
            }
            held = true;
        }
        let _ = held;
        match settings::slot("batch") {
            Err(e) => {
                db::record_failure(kind, &sha256, "", "submit", "blocked", &e)?;
                let mut row = db::item(kind, &sha256)?;
                replies.push(reply(row.as_mut(), kind, &sha256, named.path.as_deref()));
            }
            Ok(_) => return Err(not_yet()),
        }
    }
    mcp::changed(mcp::STATUS);
    Ok(counted(replies).into())
}
