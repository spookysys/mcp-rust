//! The flow of one item, arrival to reply: claims, reservations, asking, submitting, polling.
//!
//! The bare-door tools live here, around three small mechanisms. A **claim** is an in-memory key
//! behind a mutex and a condvar: one call works on one item at a time, holds the claim for one
//! step of work, and its guard's `Drop` releases it, so a panic releases it too. A
//! **reservation** is on the row: the id of the `batch` call that prepared it and means to submit
//! it, checked again under the claim at submit time, which is what stops an item being paid for
//! twice. A **poll** asks a provider which of its batches ended, one listing per provider, always
//! behind an answer, never on a timer.
//!
//! Three rules keep the waiting safe: no call holds a claim while it waits for another, the
//! submit step claims its rows in sorted order, and a waiter that wakes re-reads the row and acts
//! on what it finds rather than copying anybody's result.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use mcp::{Ctx, Out, Value, journal, json, xdg};
use net::tz;

use crate::dialect::{Collected, Failure, News, Wire};
use crate::{db, dialect, gemini, openai, prepare, settings};

/// A list call takes at most this many items: a request line is capped at 1 MiB by the lib, and a
/// longer list is refused by name rather than truncated by the transport.
pub const MAX_ITEMS: usize = 1000;

/// A batch is due for a poll when its last one is older than this.
const POLL_SECONDS: i64 = 60;

/// The piggyback rule: any request polls a batch submitted longer ago than this and not polled
/// within it, so a batch whose submitter never came back is still collected.
const PIGGYBACK_SECONDS: i64 = 3600;

/// Where one item's parts live.
pub fn parts_dir(kind: &str, sha256: &str) -> Result<PathBuf, String> {
    Ok(xdg::data("mediacaption")?
        .join("parts")
        .join(format!("{sha256}-{kind}")))
}

/// A provider's answer with every `null` removed, object fields and array entries alike. Nothing
/// on this wire may be null, and `inspect` returns the stored response as it is.
fn scrub_nulls(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, scrub_nulls(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .filter(|v| !v.is_null())
                .map(scrub_nulls)
                .collect(),
        ),
        other => other,
    }
}

/// A stored UTC time, written for the wire: this machine's wall clock with its offset.
pub fn wire_time(stored: &str) -> Value {
    match tz::parse(stored) {
        Ok(when) => json!(tz::format(when)),
        Err(_) => json!(stored),
    }
}

/// The stored form of "this many seconds ago", for comparing against the table's times.
fn ago(seconds: i64) -> String {
    net::Stamp::from_unix(net::Stamp::now().unix() - seconds).iso()
}

// ---- claims ----------------------------------------------------------------------------------------

static HELD: Mutex<Vec<String>> = Mutex::new(Vec::new());
static FREED: Condvar = Condvar::new();

/// The claim on one item or one poll, released by `Drop`, so a panic releases it too.
pub struct Claim {
    key: String,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut held = mcp::lock(&HELD, "the claims");
        held.retain(|key| *key != self.key);
        FREED.notify_all();
        journal::debug!("claim released key={}", self.key);
    }
}

/// Wait a beat on the condvar. A poisoned claim set stops the daemon, as every poisoned lock here
/// does: a panic left it half-written, and serving from it anyway breeds stranger faults later.
fn a_beat(
    held: std::sync::MutexGuard<'static, Vec<String>>,
) -> std::sync::MutexGuard<'static, Vec<String>> {
    match FREED.wait_timeout(held, Duration::from_secs(1)) {
        Ok((held, _)) => held,
        Err(_) => {
            journal::error!("the claim set is poisoned; stopping");
            std::process::abort();
        }
    }
}

fn item_key(kind: &str, sha256: &str) -> String {
    format!("item:{kind}/{sha256}")
}

fn poll_key(provider: &str) -> String {
    format!("poll:{}", provider.to_ascii_lowercase())
}

/// Take the claim on `key`, waiting for whoever holds it. `stop` is read each second, so a
/// cancelled caller leaves instead of waiting on work it no longer wants.
fn claim(key: &str, stop: &dyn Fn() -> bool) -> Option<Claim> {
    let mut held = mcp::lock(&HELD, "the claims");
    let mut waited = false;
    loop {
        if !held.iter().any(|k| k == key) {
            held.push(key.to_owned());
            drop(held);
            journal::debug!("claim taken key={key} waited={waited}");
            return Some(Claim {
                key: key.to_owned(),
            });
        }
        if stop() {
            return None;
        }
        if !waited {
            journal::debug!("claim wait key={key}");
            waited = true;
        }
        held = a_beat(held);
    }
}

/// Take the claim only if it is free. A poll that finds the provider claimed does nothing,
/// because the holder will store the result.
fn try_claim(key: &str) -> Option<Claim> {
    let mut held = mcp::lock(&HELD, "the claims");
    if held.iter().any(|k| k == key) {
        return None;
    }
    held.push(key.to_owned());
    drop(held);
    journal::debug!("claim taken key={key} waited=false");
    Some(Claim {
        key: key.to_owned(),
    })
}

/// Wait until `key` is free, without taking it: the holder is about to store the result this
/// caller wants to read. Holds nothing while it waits.
fn wait_free(key: &str, stop: &dyn Fn() -> bool) {
    let mut held = mcp::lock(&HELD, "the claims");
    while held.iter().any(|k| k == key) {
        if stop() {
            return;
        }
        held = a_beat(held);
    }
}

fn item_claimed(kind: &str, sha256: &str) -> bool {
    let key = item_key(kind, sha256);
    mcp::lock(&HELD, "the claims").contains(&key)
}

// ---- the registry of live batch calls --------------------------------------------------------------

static CALLS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static NEXT_CALL: AtomicU64 = AtomicU64::new(1);

/// One running `batch` call. While its id is in the registry, its reservations are live; the
/// guard's `Drop` ends that, so a cancelled or crashed call leaves only dead reservations, and
/// nothing waits on a call that will not submit.
struct BatchCall {
    id: String,
}

impl BatchCall {
    fn begin() -> BatchCall {
        let id = format!("call-{}", NEXT_CALL.fetch_add(1, Ordering::Relaxed));
        mcp::lock(&CALLS, "the batch calls").push(id.clone());
        BatchCall { id }
    }
}

impl Drop for BatchCall {
    fn drop(&mut self) {
        mcp::lock(&CALLS, "the batch calls").retain(|id| *id != self.id);
    }
}

fn reservation_live(id: &str) -> bool {
    mcp::lock(&CALLS, "the batch calls")
        .iter()
        .any(|c| *c == id)
}

// ---- naming an item --------------------------------------------------------------------------------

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
    Ok(Named { kind, path, sha256 })
}

/// One item of a list call, and whether it can be worked on: `Err` names what is wrong with it.
pub type Checked = (Named, Result<(), String>);

/// The items of a list call, or a refusal naming what is wrong with the list as a whole.
pub fn items_of(ctx: &Ctx, takes_path: bool) -> Result<Vec<Checked>, String> {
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
    let meta = std::fs::metadata(p).map_err(|e| format!("cannot read `{path}`: {e}"))?;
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
        journal::info!("parts expired kind={} sha256={}", row.kind, row.sha256);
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

// ---- the reply for one item ------------------------------------------------------------------------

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
            if parts && let Some(expires) = &row.expires {
                out["expires"] = wire_time(expires);
            }
            // The last poll of its batch may have failed; the item carries that, so a person sees
            // a bad key instead of an item stuck for no reason.
            if let Some(batch) = &row.batch
                && let Ok(Some(brow)) = db::batch_row(batch)
                && let Some(problem) = brow.problem
            {
                out["problem"] = json!(problem);
            }
        }
        "failed" => {
            out["state"] = json!("failed");
            out["needs_original"] = json!(!parts);
            for (key, value) in [
                ("class", &row.class),
                ("step", &row.step),
                ("error", &row.error),
            ] {
                if let Some(value) = value {
                    out[key] = json!(value);
                }
            }
            if parts && let Some(expires) = &row.expires {
                out["expires"] = wire_time(expires);
            }
        }
        // A `prepared` row: reserved by a live call means a submit is coming; a dead reservation
        // means the call that prepared it ended without sending.
        _ => {
            if row.reserved.as_deref().is_some_and(reservation_live) {
                out["state"] = json!("working");
                out["needs_original"] = json!(true);
            } else {
                out["state"] = json!("failed");
                out["needs_original"] = json!(!parts);
                out["class"] = json!("transient");
                out["step"] = json!("submit");
                out["error"] = json!("the call that prepared it ended before sending");
                if parts && let Some(expires) = &row.expires {
                    out["expires"] = wire_time(expires);
                }
            }
        }
    }
    out
}

/// A caption a call found in the table instead of asking for it: count the hit, then the reply.
/// Every hit passes here, so this is where a hit is defined: a caller named the item, and the
/// caption was already there. A fresh answer and the page's list go through `reply` alone.
fn served(row: &mut db::Row, path: Option<&str>) -> Result<Value, String> {
    let (kind, sha256) = (row.kind.clone(), row.sha256.clone());
    db::hit(&kind, &sha256)?;
    Ok(reply(Some(row), &kind, &sha256, path))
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

// ---- preparing -------------------------------------------------------------------------------------

/// Prepare `path` into the item's parts directory and write the `prepared` row. A `Fault` is
/// recorded on the row and handed back; a broken table is the call's error. `watched` is the
/// file's size and mtime from before it was hashed: a file that changed in between would give
/// parts that do not match the hash.
pub fn prepare_parts(
    kind: &'static prepare::Kind,
    sha256: &str,
    path: &str,
    watched: Option<(u64, std::time::SystemTime)>,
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
    let made = prepare::prepare(kind, Path::new(path), &effective.values, &dir);

    // The changed-file check: what the file is now must be what was hashed.
    let made = match (made, watched) {
        (Ok(parts), Some((size, mtime))) => {
            let same = std::fs::metadata(path)
                .ok()
                .and_then(|m| Some((m.len(), m.modified().ok()?)))
                .is_some_and(|now| now == (size, mtime));
            if same {
                Ok(parts)
            } else {
                let _ = std::fs::remove_dir_all(&dir);
                Err(prepare::Fault::Rejected(
                    "the file changed while it was read".to_owned(),
                ))
            }
        }
        (made, _) => made,
    };

    match made {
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

/// The parts as the row records them, rebuilt for a request: the name, the mime, and the label
/// are what building a request needs, and all three are in the record.
fn parts_from_record(row: &db::Row) -> Result<Vec<prepare::Part>, String> {
    let recorded: Value = row
        .parts
        .as_deref()
        .and_then(|text| mcp::serde_json::from_str(text).ok())
        .ok_or("the row records no parts")?;
    let list = recorded
        .as_array()
        .ok_or("the parts record is not a list")?;
    let mut parts = Vec::new();
    for entry in list {
        let name = entry["name"]
            .as_str()
            .ok_or("a recorded part has no name")?
            .to_owned();
        let mime = match entry["mime"].as_str() {
            Some("audio/mpeg") => "audio/mpeg",
            Some("application/pdf") => "application/pdf",
            Some("image/jpeg") => "image/jpeg",
            // A record without a mime: the name says what it is.
            _ if name.ends_with(".mp3") => "audio/mpeg",
            _ if name.ends_with(".pdf") => "application/pdf",
            _ => "image/jpeg",
        };
        parts.push(prepare::Part {
            name,
            bytes: entry["bytes"].as_u64().unwrap_or(0),
            mime,
            label: entry["label"].as_str().map(str::to_owned),
            width: entry["width"].as_i64(),
            height: entry["height"].as_i64(),
            duration: entry["duration"].as_f64(),
            sample_rate: entry["sample_rate"].as_i64(),
            channels: entry["channels"].as_i64(),
            bitrate: entry["bitrate"].as_i64(),
        });
    }
    Ok(parts)
}

// ---- asking the interactive model ------------------------------------------------------------------

/// Ask, but give up waiting after `wait` and answer `working` instead - the work goes on.
///
/// A `caption` call used to block until the model answered, however long that took. The daemon
/// allows ten minutes; a client allows about one, and when its patience ran out it learned nothing
/// at all: no state, no hash, no way to ask again. The work still finished and the caption still
/// landed, so the worst case was a call that succeeded and a caller that believed it had failed.
/// A real video caption measured 62 seconds, which is exactly that case.
///
/// So the ask moves to a thread that owns the item's claim, and this waits on it for `wait`. Past
/// that the reply says `working` and carries the hash to come back with, `lookup` collects the
/// caption when it lands, and nothing is asked twice: the claim stays held until the ask ends, so
/// a second call waits on it rather than paying again. `None` waits as long as the ask itself may.
fn ask_within(
    kind: &'static prepare::Kind,
    sha256: &str,
    path: Option<&str>,
    held: Claim,
    wait: Option<Duration>,
) -> Result<Value, String> {
    let Some(limit) = wait else {
        let answered = ask_synchronous(kind, sha256, path);
        drop(held);
        return answered;
    };
    let (tell, hear) = std::sync::mpsc::channel();
    let (mine, path_of_mine) = (sha256.to_owned(), path.map(str::to_owned));
    std::thread::spawn(move || {
        // The claim goes with the work, not with the caller: it is released when the ask ends.
        let _held = held;
        let answered = ask_synchronous(kind, &mine, path_of_mine.as_deref());
        // Nobody may be listening any more, which is the whole point of this.
        let _ = tell.send(answered);
    });
    match hear.recv_timeout(limit) {
        Ok(answered) => answered,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            journal::info!(
                "caption kind={} sha256={sha256} still going after {:.3}s; answering working",
                kind.name,
                limit.as_secs_f64()
            );
            // The parts are on disk, so the file is not needed again whatever happens next.
            let mut out = json!({
                "kind": kind.name, "sha256": sha256,
                "state": "working", "needs_original": false,
            });
            if let Some(path) = path {
                out["path"] = json!(path);
            }
            Ok(out)
        }
        // The thread ended without sending, which is a panic inside the ask. The lib turns this
        // call into a failed one, and the row keeps whatever the ask managed to record.
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err("the ask ended without an answer; see the journal for the backtrace".to_owned())
        }
    }
}

/// Ask the `synchronous` model for one item whose parts are on disk, with the item's claim held by
/// the caller. Records the attempt, stores the outcome, answers the fresh row, and deletes the
/// parts right after a caption lands.
fn ask_synchronous(
    kind: &'static prepare::Kind,
    sha256: &str,
    path: Option<&str>,
) -> Result<Value, String> {
    let (provider, model) = match settings::slot("synchronous") {
        Ok(chosen) => chosen,
        Err(e) => {
            journal::info!("ask kind={} sha256={sha256} blocked: {e}", kind.name);
            db::record_failure(kind.name, sha256, "", "ask", "blocked", &e)?;
            mcp::changed(mcp::STATUS);
            let mut row = db::item(kind.name, sha256)?;
            return Ok(reply(row.as_mut(), kind.name, sha256, path));
        }
    };
    let full = format!("{}/{model}", provider.provider);
    let began = std::time::Instant::now();
    let outcome = (|| -> Result<(), Failure> {
        let wire = Wire::open(&provider)?;
        let row = db::item(kind.name, sha256)
            .map_err(Failure::transient)?
            .ok_or_else(|| Failure::transient("the row vanished"))?;
        let parts = parts_from_record(&row).map_err(Failure::transient)?;
        let dir = parts_dir(kind.name, sha256).map_err(Failure::transient)?;
        // The prompt in force now: a prompt change applies to items asked after it.
        let all = settings::all().map_err(Failure::transient)?;
        let mut problems = Vec::new();
        let prompt = settings::effective(kind, &all, &mut problems).prompt;

        journal::info!("ask kind={} sha256={sha256} model={full}", kind.name);
        let answer = match wire.dialect {
            dialect::Dialect::Gemini => {
                let (_, scrubbed) = gemini::request(&dir, &parts, &prompt)?;
                db::asked(
                    kind.name,
                    sha256,
                    &provider.provider,
                    &provider.dialect,
                    &full,
                    &prompt,
                    &scrubbed.to_string(),
                )
                .map_err(Failure::transient)?;
                gemini::ask(&wire, &model, &dir, &parts, &prompt)?.0
            }
            dialect::Dialect::OpenAi => {
                let (_, scrubbed) = openai::request(&dir, &parts, &prompt, &model)?;
                db::asked(
                    kind.name,
                    sha256,
                    &provider.provider,
                    &provider.dialect,
                    &full,
                    &prompt,
                    &scrubbed.to_string(),
                )
                .map_err(Failure::transient)?;
                openai::ask(&wire, &model, &dir, &parts, &prompt)?.0
            }
        };
        db::done_item(
            kind.name,
            sha256,
            &answer.caption,
            answer.model_version.as_deref(),
            &scrub_nulls(answer.response).to_string(),
        )
        .map_err(Failure::transient)?;
        let _ = std::fs::remove_dir_all(&dir);
        journal::info!(
            "done kind={} sha256={sha256} model={full} ms={}",
            kind.name,
            began.elapsed().as_millis()
        );
        Ok(())
    })();
    if let Err(failure) = outcome {
        journal::warn!(
            "ask failed kind={} sha256={sha256} class={} error={}",
            kind.name,
            failure.class,
            failure.message
        );
        let body = failure
            .body
            .as_ref()
            .map(|body| scrub_nulls(body.clone()).to_string());
        db::ask_failed(
            kind.name,
            sha256,
            failure.class,
            &failure.message,
            body.as_deref(),
        )?;
    }
    let mut row = db::item(kind.name, sha256)?;
    Ok(reply(row.as_mut(), kind.name, sha256, path))
}

// ---- polling ---------------------------------------------------------------------------------------

/// Start a poll of each named provider, behind the caller's answer: one thread per provider, each
/// giving up at once if another poll of that provider is already running.
pub fn poll_providers(providers: Vec<String>) {
    for provider in providers {
        std::thread::spawn(move || {
            if let Some(held) = try_claim(&poll_key(&provider)) {
                poll_one(&provider);
                drop(held);
            }
        });
    }
}

/// Poll one provider: one listing, then results only for what ended. The caller holds the poll
/// claim.
fn poll_one(name: &str) {
    let outcome = (|| -> Result<bool, String> {
        let all = settings::all()?;
        let Some(provider) = settings::find_provider(&all, name) else {
            journal::warn!("poll provider={name}: not a provider any more");
            return Ok(false);
        };
        let ours = db::open_of(&provider.provider)?;
        if ours.is_empty() {
            return Ok(false);
        }
        let ids: Vec<String> = ours.iter().map(|b| b.id.clone()).collect();
        journal::debug!("poll provider={name} batches={}", ids.len());
        let wire = match Wire::open(provider) {
            Ok(wire) => wire,
            Err(f) => {
                db::poll_problem_all(&provider.provider, &format!("{}: {}", f.class, f.message))?;
                journal::warn!("poll provider={name} failed: {}", f.message);
                return Ok(true);
            }
        };
        let news = match wire.dialect {
            dialect::Dialect::Gemini => gemini::list(&wire, &ids),
            dialect::Dialect::OpenAi => openai::list(&wire, &ids),
        };
        let news = match news {
            Ok(news) => news,
            Err(f) => {
                db::poll_problem_all(&provider.provider, &format!("{}: {}", f.class, f.message))?;
                journal::warn!("poll provider={name} listing failed: {}", f.message);
                return Ok(true);
            }
        };
        let mut moved = false;
        for (id, word) in news {
            match word {
                News::Running => db::polled_fine(&id)?,
                News::Puzzling(status) => db::poll_problem(
                    &id,
                    &format!("status `{status}` is not one the documentation has"),
                )?,
                News::Gone => {
                    journal::warn!("batch={id} provider={name} gone: closing");
                    db::close_batch_failing_items(
                        &id,
                        "collect",
                        "transient",
                        "the provider no longer knows this batch",
                    )?;
                    moved = true;
                }
                News::Ended => {
                    journal::info!("batch={id} provider={name} ended: collecting");
                    collect_one(&wire, &id)?;
                    moved = true;
                }
            }
        }
        Ok(moved)
    })();
    match outcome {
        Ok(true) => mcp::changed(mcp::STATUS),
        Ok(false) => {}
        Err(e) => journal::error!("poll provider={name}: {e}"),
    }
}

/// Fetch one ended batch and land it: one transaction, then the parts of the finished items go.
fn collect_one(wire: &Wire, id: &str) -> Result<(), String> {
    let fetched = match wire.dialect {
        dialect::Dialect::Gemini => gemini::results(wire, id),
        dialect::Dialect::OpenAi => openai::results(wire, id),
    };
    match fetched {
        Err(f) if f.message.starts_with("HTTP 404") => {
            journal::warn!("batch={id} answers 404: closing");
            db::close_batch_failing_items(
                id,
                "collect",
                "transient",
                "the provider no longer knows this batch",
            )?;
        }
        Err(f) => {
            db::poll_problem(id, &format!("{}: {}", f.class, f.message))?;
            journal::warn!("collect batch={id} failed: {}", f.message);
        }
        Ok(Collected::Refused(said)) => {
            journal::warn!("batch={id} refused by the provider: {said}");
            db::close_batch_failing_items(id, "submit", "rejected", &said)?;
        }
        Ok(Collected::Items(results)) => {
            let mut done = Vec::new();
            let mut failed = Vec::new();
            for result in results {
                let Some((kind, sha256)) = result.key.split_once('/') else {
                    continue;
                };
                match result.outcome {
                    Ok(answer) => done.push((
                        kind.to_owned(),
                        sha256.to_owned(),
                        answer.caption,
                        answer.model_version,
                        scrub_nulls(answer.response).to_string(),
                    )),
                    Err(f) => failed.push((kind.to_owned(), sha256.to_owned(), f.class, f.message)),
                }
            }
            let finished = db::collect(id, &done, &failed)?;
            journal::info!(
                "collected batch={id} done={} failed={}",
                done.len(),
                failed.len()
            );
            for (kind, sha256) in finished {
                if let Ok(dir) = parts_dir(&kind, &sha256) {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
    }
    Ok(())
}

/// The providers with a batch polled before `last_poll_before`, one name each.
fn due_providers(rows: &[db::BatchRow], last_poll_before: &str) -> Vec<String> {
    let mut providers: Vec<String> = Vec::new();
    for row in rows {
        if row.polled.as_str() < last_poll_before
            && !providers
                .iter()
                .any(|p| p.eq_ignore_ascii_case(&row.provider))
        {
            providers.push(row.provider.clone());
        }
    }
    providers
}

/// The piggyback rule: on any request, a batch submitted over an hour ago and not polled in the
/// last hour is polled behind the answer, so a batch whose submitter never came back is still
/// collected the next time anybody uses the daemon for anything.
pub fn piggyback() {
    let Ok(rows) = db::open_batch_rows() else {
        return;
    };
    let hour_ago = ago(PIGGYBACK_SECONDS);
    let stale: Vec<db::BatchRow> = rows
        .into_iter()
        .filter(|row| row.submitted < hour_ago && row.polled < hour_ago)
        .collect();
    if !stale.is_empty() {
        poll_providers(due_providers(&stale, &db::now()));
    }
}

// ---- the bare-door tools ---------------------------------------------------------------------------

/// The five kinds, their settings in force, their prompts, and the tables a setting must come from.
pub fn list_kinds(_: &Ctx) -> Result<Out, String> {
    piggyback();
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

/// The state of each named item, from the table, at once. What it does beyond reading: a poll of
/// each batch among the items whose last poll is over 60 s old starts behind the answer.
pub fn lookup(ctx: &Ctx) -> Result<Out, String> {
    piggyback();
    let items = items_of(ctx, false)?;
    let mut replies = Vec::new();
    let mut batches: Vec<db::BatchRow> = Vec::new();
    let mut hits = 0;
    for (named, well) in items {
        if let Err(e) = well {
            replies.push(refused(&named, "hash", e));
            continue;
        }
        let sha256 = named.sha256.as_deref().expect("lookup items carry a hash");
        // A claimed item is being worked on right now, and a read never waits on work in flight.
        if item_claimed(named.kind.name, sha256) {
            replies.push(json!({
                "kind": named.kind.name, "sha256": sha256,
                "state": "working", "needs_original": true,
            }));
            continue;
        }
        let mut row = db::item(named.kind.name, sha256)?;
        if let Some(row) = &row
            && row.state == "batched"
            && let Some(id) = &row.batch
            && let Some(brow) = db::batch_row(id)?
            && brow.closed.is_none()
            && !batches.iter().any(|b| b.id == brow.id)
        {
            batches.push(brow);
        }
        replies.push(match row.as_mut().filter(|r| r.state == "done") {
            Some(row) => {
                hits += 1;
                served(row, None)?
            }
            None => reply(row.as_mut(), named.kind.name, sha256, None),
        });
    }
    poll_providers(due_providers(&batches, &ago(POLL_SECONDS)));
    // A hit moves the card's totals, and nothing else here writes the table.
    if hits > 0 {
        mcp::changed(mcp::STATUS);
    }
    Ok(counted(replies).into())
}

/// Everything recorded about each named item.
pub fn inspect(ctx: &Ctx) -> Result<Out, String> {
    piggyback();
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
        for (key, value) in [
            ("hits", row.hits),
            ("asks", row.asks),
            ("failures", row.failures),
        ] {
            out[key] = json!(value);
        }
        for (key, value) in [("asked", &row.asked), ("answered", &row.answered)] {
            if let Some(time) = value {
                out[key] = wire_time(time);
            }
        }
        if let Some(batch) = &row.batch
            && let Some(brow) = db::batch_row(batch)?
        {
            out["submitted"] = wire_time(&brow.submitted);
            if let Some(closed) = &brow.closed {
                out["collected"] = wire_time(closed);
            }
        }
        replies.push(out);
    }
    Ok(json!({ "items": replies }).into())
}

/// Drop the kept parts now; with `drop_caption`, the row and its caption too.
pub fn discard(ctx: &Ctx) -> Result<Out, String> {
    piggyback();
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
        let Some(_held) = claim(&item_key(kind, sha256), &|| ctx.cancelled()) else {
            return Err("cancelled".to_owned());
        };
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

/// How long `caption` waits for the model before it answers `working` instead. Fifty seconds sits
/// inside the minute most clients allow a tool call, so the caller hears something rather than
/// losing the connection on work that is going fine.
const WAIT_DEFAULT: f64 = 50.0;

/// One item, now: from the table if it is there, else prepared and asked of the `synchronous`
/// model. It waits `wait` seconds for the model and then answers `working` with the hash, unless
/// `wait` is 0, which waits for as long as the ask itself may. The card is pushed once at the end,
/// whatever happened: a hit moves its totals, and everything else moves its counts.
pub fn caption(ctx: &Ctx) -> Result<Out, String> {
    let out = caption_now(ctx);
    mcp::changed(mcp::STATUS);
    out
}

fn caption_now(ctx: &Ctx) -> Result<Out, String> {
    piggyback();
    let named = named(ctx.args, true)?;
    let kind = named.kind;
    let stop = || ctx.cancelled();
    // 0 means "no deadline of my own", for a caller that can wait as long as the daemon will.
    // Fractions are allowed, because a test that wants the `working` path without a slow model
    // asks for a hundredth of a second, and nothing is gained by making it round up to one.
    let seconds = match ctx.args.get("wait") {
        None => WAIT_DEFAULT,
        Some(given) => given
            .as_f64()
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            .ok_or(
                "`wait` must be a number of seconds, 0 or more; 0 waits for as long as it takes",
            )?,
    };
    let wait = (seconds > 0.0).then(|| Duration::from_secs_f64(seconds));

    // A hash is trusted for a hit: the row is looked up before any file is opened.
    if let Some(sha256) = &named.sha256
        && let Some(mut row) = db::item(kind.name, sha256)?
        && row.state == "done"
    {
        journal::info!("caption kind={} sha256={sha256} hit", kind.name);
        return Ok(served(&mut row, named.path.as_deref())?.into());
    }

    // Resolve the hash, checking a given one against the file, and remembering the file's shape
    // so preparation can see it change.
    let (sha256, watched) = match &named.path {
        Some(path) => {
            let watched = std::fs::metadata(path)
                .ok()
                .and_then(|m| Some((m.len(), m.modified().ok()?)));
            let computed = hash_file(path, stop)?;
            if let Some(given) = &named.sha256
                && *given != computed
            {
                return Err(format!(
                    "the file at {path} hashes to {computed}, not {given}: the wrong file, or it changed"
                ));
            }
            (computed, watched)
        }
        None => (named.sha256.clone().expect("named() requires one"), None),
    };
    let path = named.path.as_deref();

    loop {
        let Some(held) = claim(&item_key(kind.name, &sha256), &stop) else {
            return Err("cancelled".to_owned());
        };
        let mut row = db::item(kind.name, &sha256)?;
        match row.as_ref().map(|r| r.state.as_str()) {
            Some("done") => {
                journal::info!("caption kind={} sha256={sha256} hit", kind.name);
                let row = row.as_mut().expect("matched a row");
                return Ok(served(row, path)?.into());
            }
            Some("batched") => {
                let batch = row.as_ref().and_then(|r| r.batch.clone());
                let brow = match &batch {
                    Some(id) => db::batch_row(id)?.filter(|b| b.closed.is_none()),
                    None => None,
                };
                // One check before the money is spent twice: unless the batch was polled in the
                // last 60 s, poll it in line; a finished batch is collected and its caption
                // reported, paid for once. A batch another call is polling is about to be stored:
                // release the claim, wait for that poll, and read the row again.
                if let Some(brow) = brow
                    && brow.polled < ago(POLL_SECONDS)
                {
                    match try_claim(&poll_key(&brow.provider)) {
                        Some(polling) => {
                            journal::debug!("caption polls batch={} in line", brow.id);
                            poll_one(&brow.provider);
                            drop(polling);
                            let mut fresh = db::item(kind.name, &sha256)?;
                            if let Some(done) = fresh.as_mut().filter(|r| r.state == "done") {
                                return Ok(served(done, path)?.into());
                            }
                            row = fresh;
                        }
                        None => {
                            drop(held);
                            wait_free(&poll_key(&brow.provider), &stop);
                            continue;
                        }
                    }
                }
                // Still batched: `caption` means now. Ask from the parts, or from the file when
                // the parts are gone and a path was given; with neither, the row as it is. The
                // open batch keeps running, and its answer is skipped later because the row is
                // done.
                let held_parts = row.as_mut().map(parts_present).unwrap_or(false);
                if !held_parts {
                    match path {
                        Some(path) => {
                            if prepare_parts(kind, &sha256, path, watched)?.is_some() {
                                let mut fresh = db::item(kind.name, &sha256)?;
                                return Ok(
                                    reply(fresh.as_mut(), kind.name, &sha256, Some(path)).into()
                                );
                            }
                        }
                        None => {
                            return Ok(reply(row.as_mut(), kind.name, &sha256, path).into());
                        }
                    }
                }
                return Ok(ask_within(kind, &sha256, path, held, wait)?.into());
            }
            other => {
                // `none`, `failed`, or `prepared`: the ask path. A live reservation is taken away;
                // the batch call that holds it finds it gone at submit time and skips it.
                if other == Some("prepared") {
                    journal::debug!(
                        "caption kind={} sha256={sha256} takes the reservation",
                        kind.name
                    );
                    db::take_reservation(kind.name, &sha256)?;
                }
                let held_parts = row.as_mut().map(parts_present).unwrap_or(false);
                if !held_parts {
                    let Some(path) = path else {
                        // By hash alone with nothing behind it: the row as it is says what to do.
                        return Ok(reply(row.as_mut(), kind.name, &sha256, None).into());
                    };
                    if prepare_parts(kind, &sha256, path, watched)?.is_some() {
                        let mut fresh = db::item(kind.name, &sha256)?;
                        return Ok(reply(fresh.as_mut(), kind.name, &sha256, Some(path)).into());
                    }
                }
                return Ok(ask_within(kind, &sha256, path, held, wait)?.into());
            }
        }
    }
}

/// Many items toward the batch model: look up, prepare what is new, submit everything held in as
/// few provider batches as the size limit allows, and answer once, at the end.
pub fn batch(ctx: &Ctx) -> Result<Out, String> {
    piggyback();
    let call = BatchCall::begin();
    let items = items_of(ctx, true)?;
    let total = items.len();
    let mut replies: Vec<Option<Value>> = vec![None; total];
    // The items this call means to submit: reply index, kind, hash.
    let mut pending: Vec<(usize, &'static prepare::Kind, String)> = Vec::new();

    for (i, (named, well)) in items.into_iter().enumerate() {
        if ctx.cancelled() {
            return Err("cancelled".to_owned());
        }
        let kind = named.kind;
        let step = |message: &str| {
            ctx.progress((i + 1) as f64, Some(total as f64), message);
        };
        if let Err(e) = well {
            step(&e);
            replies[i] = Some(refused(&named, "hash", e));
            continue;
        }

        let stop = || ctx.cancelled();
        let (sha256, watched) = match &named.path {
            Some(path) => {
                let watched = std::fs::metadata(path)
                    .ok()
                    .and_then(|m| Some((m.len(), m.modified().ok()?)));
                match hash_file(path, stop) {
                    Ok(computed) => {
                        if let Some(given) = &named.sha256
                            && *given != computed
                        {
                            replies[i] = Some(refused(
                                &named,
                                "hash",
                                format!(
                                    "the file at {path} hashes to {computed}, not {given}: the wrong file, or it changed"
                                ),
                            ));
                            continue;
                        }
                        (computed, watched)
                    }
                    Err(e) => {
                        step(&e);
                        replies[i] = Some(refused(&named, "hash", e));
                        continue;
                    }
                }
            }
            None => (named.sha256.clone().expect("named() requires one"), None),
        };
        // A duplicate within one call is answered twice with the same result, filled in at the
        // end from wherever its first appearance landed.
        if let Some((first, _, _)) = pending
            .iter()
            .find(|(_, k, s)| k.name == kind.name && *s == sha256)
        {
            replies[i] = Some(json!({ "duplicate_of": first }));
            step("duplicate");
            continue;
        }

        let shown = named
            .path
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| sha256.chars().take(12).collect());

        let Some(_held) = claim(&item_key(kind.name, &sha256), &stop) else {
            return Err("cancelled".to_owned());
        };
        let mut row = db::item(kind.name, &sha256)?;
        match row.as_ref().map(|r| r.state.as_str()) {
            Some("done") => {
                step(&format!("{shown}: hit"));
                let row = row.as_mut().expect("matched a row");
                replies[i] = Some(served(row, named.path.as_deref())?);
            }
            Some("batched") => {
                step(&format!("{shown}: already batched"));
                replies[i] = Some(reply(
                    row.as_mut(),
                    kind.name,
                    &sha256,
                    named.path.as_deref(),
                ));
            }
            _ => {
                // Prepared (live or dead), failed with parts, or new with a path: reserve it for
                // this call. Without parts and without a path, the row as it is.
                let held_parts = row.as_mut().map(parts_present).unwrap_or(false);
                if !held_parts {
                    let Some(path) = named.path.as_deref() else {
                        replies[i] = Some(reply(row.as_mut(), kind.name, &sha256, None));
                        continue;
                    };
                    step(&format!("{shown}: preparing"));
                    if prepare_parts(kind, &sha256, path, watched)?.is_some() {
                        let mut fresh = db::item(kind.name, &sha256)?;
                        replies[i] = Some(reply(fresh.as_mut(), kind.name, &sha256, Some(path)));
                        continue;
                    }
                }
                db::reserve(kind.name, &sha256, &call.id)?;
                pending.push((i, kind, sha256.clone()));
                step(&format!("{shown}: ready to submit"));
            }
        }
    }

    // Polls before the submit, so a client that only ever calls `batch` still sees its earlier
    // batches collected on the next lookup.
    if let Ok(rows) = db::open_batch_rows() {
        poll_providers(due_providers(&rows, &ago(POLL_SECONDS)));
    }

    if !pending.is_empty() {
        submit_pending(ctx, &call, &mut replies, pending)?;
    }

    // Fill the duplicates from their first appearance.
    for i in 0..replies.len() {
        if let Some(first) = replies[i].as_ref().and_then(|r| r["duplicate_of"].as_u64()) {
            replies[i] = replies[first as usize].clone();
        }
    }
    let replies: Vec<Value> = replies
        .into_iter()
        .map(|r| r.expect("every item answered"))
        .collect();
    mcp::changed(mcp::STATUS);
    Ok(counted(replies).into())
}

/// Submit this call's reserved rows. The claims are taken in sorted order, so no cycle of waiters
/// can form, and the reservation is re-read under each claim: a row a `caption` call took over in
/// the meantime is skipped and reported as its work.
fn submit_pending(
    ctx: &Ctx,
    call: &BatchCall,
    replies: &mut [Option<Value>],
    mut pending: Vec<(usize, &'static prepare::Kind, String)>,
) -> Result<(), String> {
    pending.sort_by(|a, b| (a.1.name, &a.2).cmp(&(b.1.name, &b.2)));
    let stop = || ctx.cancelled();

    // A slot nobody filled, or a keyring that will not answer, fails every pending item at the
    // submit step, parts kept, so the retry is by hash once the person has acted.
    let fail_all = |replies: &mut [Option<Value>],
                    pending: &[(usize, &'static prepare::Kind, String)],
                    class: &str,
                    error: &str|
     -> Result<(), String> {
        for (i, kind, sha256) in pending {
            let Some(_held) = claim(&item_key(kind.name, sha256), &stop) else {
                return Err("cancelled".to_owned());
            };
            db::record_failure(kind.name, sha256, "", "submit", class, error)?;
            let mut row = db::item(kind.name, sha256)?;
            replies[*i] = Some(reply(row.as_mut(), kind.name, sha256, None));
        }
        Ok(())
    };
    let (provider, model) = match settings::slot("batch") {
        Ok(chosen) => chosen,
        Err(e) => return fail_all(replies, &pending, "blocked", &e),
    };
    let wire = match Wire::open(&provider) {
        Ok(wire) => wire,
        Err(f) => return fail_all(replies, &pending, f.class, &f.message),
    };

    // Claim and re-read each row, and build the request for what is still ours.
    let mut claims = Vec::new();
    let mut outgoing: Vec<(
        usize,
        &'static prepare::Kind,
        String,
        String,
        Value,
        Value,
        usize,
    )> = Vec::new();
    let all = settings::all()?;
    for (i, kind, sha256) in pending {
        let Some(held) = claim(&item_key(kind.name, &sha256), &stop) else {
            return Err("cancelled".to_owned());
        };
        let mut row = db::item(kind.name, &sha256)?;
        let ours = row
            .as_ref()
            .is_some_and(|r| r.reserved.as_deref() == Some(call.id.as_str()));
        if !ours {
            journal::debug!(
                "submit kind={} sha256={sha256}: the reservation was taken",
                kind.name
            );
            replies[i] = Some(reply(row.as_mut(), kind.name, &sha256, None));
            continue;
        }
        let row = row.expect("reserved rows exist");
        let build = || -> Result<(Value, Value), Failure> {
            let parts = parts_from_record(&row).map_err(Failure::transient)?;
            let dir = parts_dir(kind.name, &sha256).map_err(Failure::transient)?;
            let mut problems = Vec::new();
            let prompt = settings::effective(kind, &all, &mut problems).prompt;
            let (body, scrubbed) = match wire.dialect {
                dialect::Dialect::Gemini => gemini::request(&dir, &parts, &prompt)?,
                dialect::Dialect::OpenAi => openai::request(&dir, &parts, &prompt, &model)?,
            };
            Ok((json!([prompt, scrubbed]), body))
        };
        match build() {
            Ok((keep, body)) => {
                let size = body.to_string().len();
                let prompt = keep[0].as_str().expect("just built").to_owned();
                let scrubbed = keep[1].clone();
                claims.push(held);
                outgoing.push((i, kind, sha256, prompt, scrubbed, body, size));
            }
            Err(f) => {
                db::record_failure(kind.name, &sha256, "", "submit", f.class, &f.message)?;
                let mut fresh = db::item(kind.name, &sha256)?;
                replies[i] = Some(reply(fresh.as_mut(), kind.name, &sha256, None));
            }
        }
    }

    // Group by size under the provider's cap, in order, and send each group. The caps leave room
    // for the base64 growth and the envelope under each API's stated limit.
    let cap: usize = match wire.dialect {
        dialect::Dialect::Gemini => 19_000_000,
        dialect::Dialect::OpenAi => 190_000_000,
    };
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut group: Vec<usize> = Vec::new();
    let mut group_size = 0usize;
    for (at, entry) in outgoing.iter().enumerate() {
        if !group.is_empty() && group_size + entry.6 > cap {
            groups.push(std::mem::take(&mut group));
            group_size = 0;
        }
        group_size += entry.6;
        group.push(at);
    }
    if !group.is_empty() {
        groups.push(group);
    }

    for group in groups {
        let wire_items: Vec<(String, Value)> = group
            .iter()
            .map(|at| {
                let (_, kind, sha256, _, _, body, _) = &outgoing[*at];
                (format!("{}/{sha256}", kind.name), body.clone())
            })
            .collect();
        journal::info!(
            "submit provider={} model={model} items={}",
            provider.provider,
            wire_items.len()
        );
        let sent = match wire.dialect {
            dialect::Dialect::Gemini => gemini::submit(&wire, &model, &wire_items),
            dialect::Dialect::OpenAi => openai::submit(&wire, &wire_items),
        };
        match sent {
            Ok(id) => {
                let rows: Vec<(String, String, String, String)> = group
                    .iter()
                    .map(|at| {
                        let (_, kind, sha256, prompt, scrubbed, _, _) = &outgoing[*at];
                        (
                            kind.name.to_owned(),
                            sha256.clone(),
                            prompt.clone(),
                            scrubbed.to_string(),
                        )
                    })
                    .collect();
                db::submitted(&id, &provider.provider, &model, &provider.dialect, &rows)?;
                journal::info!("submitted batch={id} items={}", rows.len());
                for at in group {
                    let (i, kind, sha256, ..) = &outgoing[at];
                    let mut fresh = db::item(kind.name, sha256)?;
                    replies[*i] = Some(reply(fresh.as_mut(), kind.name, sha256, None));
                }
            }
            Err(f) => {
                journal::warn!(
                    "submit provider={} failed class={} error={}",
                    provider.provider,
                    f.class,
                    f.message
                );
                for at in group {
                    let (i, kind, sha256, ..) = &outgoing[at];
                    db::record_failure(kind.name, sha256, "", "submit", f.class, &f.message)?;
                    let mut fresh = db::item(kind.name, sha256)?;
                    replies[*i] = Some(reply(fresh.as_mut(), kind.name, sha256, None));
                }
            }
        }
    }
    drop(claims);
    Ok(())
}

// ---- what main and the admin door need -------------------------------------------------------------

/// The start-up walk, run once before the first connection: remove a `.new` left by a crash, a
/// parts directory with no row, and one whose row is done or past its expiry. Reservations need
/// no marking: liveness is in memory, and a fresh daemon has no live calls.
pub fn startup_walk() {
    let Ok(data) = xdg::data("mediacaption") else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(data.join("parts")) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if name.ends_with(".new") {
            journal::info!("startup: removing the incomplete {name}");
            let _ = std::fs::remove_dir_all(&path);
            continue;
        }
        // The directory is `<sha256>-<kind>`: 64 hex digits, a dash, the kind.
        let (sha256, kind) = match name.split_at_checked(64) {
            Some((sha, rest)) if rest.starts_with('-') => (sha, &rest[1..]),
            _ => {
                journal::warn!("startup: {name} is not a parts directory; removing it");
                let _ = std::fs::remove_dir_all(&path);
                continue;
            }
        };
        let keep = match db::item(kind, sha256) {
            Ok(Some(row)) => {
                row.state != "done"
                    && row
                        .expires
                        .as_deref()
                        .is_some_and(|e| e > db::now().as_str())
            }
            Ok(None) => false,
            // A table that will not answer is no reason to delete somebody's parts.
            Err(_) => true,
        };
        if !keep {
            journal::info!("startup: removing the leftover parts of {name}");
            let _ = std::fs::remove_dir_all(&path);
            let _ = db::parts_gone(kind, sha256);
        }
    }
}

/// Ask the provider's batch API for one page of its batches, for `test_provider`'s `batch` check.
///
/// It lists rather than submits, so it spends nothing and leaves nothing behind, and it is the same
/// call the poller makes, so a provider that passes this is one `collect` can work with. What it
/// proves is that the endpoint is there and this key may use it: a provider serving the dialect's
/// chat path but no batch API - OpenRouter, today - answers 404 here, which is worth knowing before
/// a `batch` call queues a thousand items against it.
pub fn probe_batch(provider: &settings::Provider) -> Result<(), Failure> {
    let wire = Wire::open(provider)?;
    // No ids to look for, so each dialect's listing fetches one page and returns.
    match wire.dialect {
        dialect::Dialect::Gemini => gemini::list(&wire, &[]).map(|_| ()),
        dialect::Dialect::OpenAi => openai::list(&wire, &[]).map(|_| ()),
    }
}

/// A short text question to one provider and model, for `test_provider`: proof that the URL, the
/// key, and the model name work together, within 20 s.
pub fn probe(provider: &settings::Provider, model: &str) -> Result<String, Failure> {
    let wire = Wire::open(provider)?;
    let no_parts: Vec<prepare::Part> = Vec::new();
    let dir = std::env::temp_dir();
    let twenty = Duration::from_secs(20);
    let answered = match wire.dialect {
        dialect::Dialect::Gemini => {
            let (body, _) = gemini::request(&dir, &no_parts, "Answer with the single word OK.")?;
            wire.send(
                "POST",
                &format!("/models/{model}:generateContent"),
                &[("Content-Type", "application/json")],
                Some(&body.to_string()),
                twenty,
            )?
        }
        dialect::Dialect::OpenAi => {
            let (body, _) =
                openai::request(&dir, &no_parts, "Answer with the single word OK.", model)?;
            wire.send(
                "POST",
                "/chat/completions",
                &[("Content-Type", "application/json")],
                Some(&body.to_string()),
                twenty,
            )?
        }
    };
    let said = match wire.dialect {
        dialect::Dialect::Gemini => answered["candidates"][0]["content"]["parts"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned(),
        dialect::Dialect::OpenAi => answered["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("")
            .to_owned(),
    };
    if said.trim().is_empty() {
        return Err(Failure::rejected("the model answered nothing"));
    }
    Ok(said.trim().to_owned())
}

/// The forget flow, shared with the admin door: wait for whoever works on the item, then delete
/// the row and the parts.
pub fn forget_item(ctx: &Ctx, kind: &'static prepare::Kind, sha256: &str) -> Result<bool, String> {
    let Some(_held) = claim(&item_key(kind.name, sha256), &|| ctx.cancelled()) else {
        return Err("cancelled".to_owned());
    };
    if let Ok(dir) = parts_dir(kind.name, sha256) {
        let _ = std::fs::remove_dir_all(dir);
    }
    db::delete_item(kind.name, sha256)
}

/// Start a poll of every open batch, for `collect`: every provider with one, due or not. Answers
/// the counts at once; what the polls find lands on the status card.
pub fn poll_everything() -> Result<(usize, i64), String> {
    let rows = db::open_batch_rows()?;
    let mut providers: Vec<String> = Vec::new();
    for row in &rows {
        if !providers
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&row.provider))
        {
            providers.push(row.provider.clone());
        }
    }
    let count = (providers.len(), rows.len() as i64);
    poll_providers(providers);
    Ok(count)
}
