//! What the reading door serves: find where something was said, read it back, and say how to carry on.
//!
//! Nothing on this door writes anywhere. The one exception to that is [`refresh_now`], which adds to
//! the search index in this daemon's own data directory. While the person has the archive on, the
//! same walk also moves what is due; the tool changes when that happens, never what moves.
//!
//! ```text
//! search          -> the turns that match, each with the conversation it is in
//! find_chats      -> the same matches, rolled up per conversation, which is the question
//!                    "where did we talk about this" rather than "what was said"
//! read_chat       -> the turns of one conversation, a window at a time, and how to continue it
//! list_chats      -> the conversations that changed most recently
//! continue_command-> the two lines that open one of them again
//! ```
//!
//! The shape every one of them answers in is the shape the rest of this workspace uses: a time is a
//! wall clock with the offset it happened at, so nobody has to know which zone this machine is in.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::Mutex;

use mcp::{Ctx, Out, Value, json};
use net::Stamp;

use crate::index::{self, Wanted};
use crate::settings;
use crate::source::{Client, Found, Role};

/// How many hits one search answers with when nobody says.
const DEFAULT_HITS: usize = 25;
/// How many hits a search will answer with at most, however many somebody asks for.
const MOST_HITS: usize = 200;
/// How many turns of a conversation one read answers with, and how much of each.
const DEFAULT_TURNS: usize = 30;
const DEFAULT_CHARS: usize = 4000;

// ---- the index, and what it is doing ---------------------------------------------------------------

/// What the index is doing right now, for a page that is watching it.
#[derive(Debug, Default, Clone)]
struct Progress {
    running: bool,
    /// The last thing the walk said, which is the conversation it is on.
    saying: String,
    /// Conversations read again by this walk, so far.
    read: usize,
    /// The last thing that went wrong, kept until the next walk starts.
    trouble: Vec<String>,
    /// When this walk started or finished.
    at: i64,
    /// When the last walk finished, for the rule that lets a search ask for another one at most
    /// hourly. A monotonic instant, because that asks "how long ago" rather than "when".
    finished: Option<std::time::Instant>,
    /// What a finished walk has to say, so that a caller who waited for somebody else's walk can be
    /// told how it went rather than being told to look for itself.
    summary: String,
}

static PROGRESS: LazyLock<Mutex<Progress>> = LazyLock::new(|| Mutex::new(Progress::default()));

fn progress() -> std::sync::MutexGuard<'static, Progress> {
    mcp::lock(&PROGRESS, "the index progress")
}

/// Read what has changed since the last time, on a thread of its own.
///
/// This is what makes the first search after a fresh install useful rather than empty: the daemon
/// starts, the walk begins, and by the time anybody asks a question there is something to answer
/// from. It is not a timer and it does not repeat: a walk happens because the daemon started or
/// because somebody called `refresh`, and then it is done.
///
/// The claim on the walk is taken here rather than in the thread, so a `refresh` that arrives in the
/// first moments sees a walk in progress and waits for it. A walk that had been claimed only once its
/// thread got going would let a caller be told "nothing had changed" about an index that was about to
/// be filled.
pub fn start_background() {
    if begin().is_err() {
        return;
    }
    std::thread::spawn(|| {
        let mut said = |line: &str| eprintln!("history: {line}");
        match walk(&mut said, &|| false) {
            Ok(tally) => eprintln!("history: {tally}"),
            Err(why) => eprintln!("history: the index could not be read: {why}"),
        }
    });
}

/// Ask for one read of the index, if the last one finished at least `after` ago.
///
/// The reading tools call this after answering: they have just read what they needed out of the
/// sources, so nothing waits on this walk. It is what keeps the index from falling hours behind,
/// which would make every later answer read more of the sources to be current.
///
/// The check and the claim are two holds of the lock rather than one, which is harmless: two callers
/// that both find the index stale both ask, and [`begin`] lets one of them through.
fn start_if_idle_for(after: std::time::Duration) -> bool {
    let due = {
        let now = progress();
        !now.running && due(now.finished, after)
    };
    if !due || begin().is_err() {
        return false;
    }
    std::thread::spawn(|| {
        let mut nothing = |_line: &str| {};
        let _ = walk(&mut nothing, &|| false);
    });
    true
}

/// Whether a walk is due, given when the last one finished. A daemon that has never walked is due.
fn due(finished: Option<std::time::Instant>, after: std::time::Duration) -> bool {
    finished.map_or(true, |finished| finished.elapsed() >= after)
}

/// Claim the one walk. A second caller is told so rather than starting another, because two walks
/// over the same stores would read everything twice and write the same rows in turn.
fn begin() -> Result<(), String> {
    let mut now = progress();
    if now.running {
        return Err("the index is already being read; wait for that one to finish".to_owned());
    }
    now.running = true;
    now.saying.clear();
    now.read = 0;
    now.summary.clear();
    now.trouble.clear();
    now.at = index::now();
    Ok(())
}

/// Read what has changed, and say how it went. The walk has already been claimed by [`begin`].
fn walk(report: &mut dyn FnMut(&str), cancelled: &dyn Fn() -> bool) -> Result<String, String> {
    let mut count = 0usize;
    let outcome = index::refresh(
        &mut |line| {
            count += 1;
            let mut now = progress();
            now.saying = line.to_owned();
            now.read = count;
            drop(now);
            report(line);
            // A page watching the card redraws on this, so it can show the walk moving rather than
            // an index that appears to be finished the moment it is asked about.
            mcp::changed(mcp::STATUS);
        },
        cancelled,
    );

    let mut now = progress();
    let tally = match outcome {
        Ok(tally) => {
            now.trouble = tally.trouble.clone();
            tally
        }
        Err(why) => {
            now.running = false;
            now.at = index::now();
            now.finished = Some(std::time::Instant::now());
            now.saying = why.clone();
            now.trouble = vec![why.clone()];
            now.summary = why.clone();
            drop(now);
            mcp::changed(mcp::STATUS);
            return Err(why);
        }
    };

    drop(now);

    // The index is current now, which is what the archive needs before anything leaves a store. The
    // walk stays running until the archive is done, so a `refresh` that waits sees the moves too.
    let moved = crate::archive::run(
        &mut |line| {
            progress().saying = line.to_owned();
            report(line);
            mcp::changed(mcp::STATUS);
        },
        cancelled,
    );

    let mut said = format!(
        "{} conversations read again, {} already current, {} no longer in their stores; {} turns in \
         the index.",
        tally.read, tally.current, tally.gone, tally.turns
    );
    if moved.moved > 0 {
        said.push_str(&format!(
            " {} moved to the archive, freeing {}.",
            moved.moved,
            index::readable(moved.freed)
        ));
    }
    if moved.recovered > 0 {
        said.push_str(&format!(
            " {} archived conversations read back into the index.",
            moved.recovered
        ));
    }
    let mut now = progress();
    now.trouble.extend(moved.trouble.iter().cloned());
    for why in &now.trouble {
        said.push_str(&format!("\n  {why}"));
    }
    now.summary = said.clone();
    now.running = false;
    now.at = index::now();
    now.finished = Some(std::time::Instant::now());
    drop(now);
    mcp::changed(mcp::STATUS);
    Ok(said)
}

/// The index, as a status card shows it.
pub fn card() -> Value {
    let now = progress();
    let mut out = json!({
        "reading": now.running,
        "saying": now.saying,
        "done": now.read,
        "at": if now.at == 0 { Value::Null } else { json!(stamp(now.at)) },
    });
    if !now.trouble.is_empty() {
        out["trouble"] = json!(now.trouble);
    }
    drop(now);

    let mut trouble: Vec<String> = Vec::new();
    match index::counts() {
        Ok(counts) => {
            out["turns"] = counts["turns"].clone();
            out["by_client"] = counts["by_client"].clone();
        }
        Err(why) => trouble.push(why),
    }
    // What the index takes on disk. A `stat`, so the card can say it as often as the page asks.
    match index::on_disk() {
        Ok(Some(bytes)) => out["on_disk"] = json!(index::readable(bytes)),
        Ok(None) => out["on_disk"] = json!("none yet"),
        Err(why) => trouble.push(why),
    }
    if !trouble.is_empty() {
        out["problem"] = json!(trouble.join("; "));
    }
    out
}

// ---- the tools -------------------------------------------------------------------------------------

/// Report coverage without reading source conversations or exposing their paths.
fn coverage() -> Result<Value, String> {
    let counts = index::counts()?;
    let (settings, settings_error) = match settings::all() {
        Ok(settings) => (settings, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    let clients: Vec<Value> = settings
        .into_iter()
        .map(|(client, setting)| {
            let held = &counts["by_client"][client.name()];
            json!({
                "client": client.name(),
                "configured": !setting.path.trim().is_empty(),
                "source_exists": !setting.path.trim().is_empty() && Path::new(&setting.path).exists(),
                "sessions": held["sessions"].as_u64().unwrap_or(0),
                "turns": held["turns"].as_u64().unwrap_or(0),
            })
        })
        .collect();
    let now = progress();
    let mut out = json!({
        "scope": "Configured local agent histories only; ChatGPT web conversations are not included.",
        "clients": clients,
        "refresh_running": now.running,
        "refresh_errors": now.trouble,
    });
    if now.at > 0 {
        out[if now.running {
            "refresh_started"
        } else {
            "refresh_finished"
        }] = json!(stamp(now.at));
    }
    if let Some(error) = settings_error {
        out["settings_error"] = json!(error);
    }
    Ok(out)
}

/// Look for something, and say which conversations it was said in.
/// How many conversations one search reads out of the sources before it stops, and how many bytes.
///
/// A search answers in a moment, so it reads the newest changed conversations and says what it left;
/// the index's own next read covers the rest. The byte cap is about a conversation the index has
/// never read: its whole file is new, and some conversations here are hundreds of megabytes.
const FRESH_CHATS: usize = 12;
const FRESH_BYTES: u64 = 32 * 1024 * 1024;
/// The most turns one search takes out of the sources, however many conversations that is. A store
/// that the index is reading at that moment has a great deal that is new, and an answer must not wait
/// for all of it.
const FRESH_TURNS: usize = 2_000;

/// The conversations the index has not caught up with, read from their sources now.
///
/// Nothing here writes, and nothing here waits for a walk: the index keeps its own appointment. What
/// a search cannot read without holding up its answer is named in the note rather than silently left
/// out: conversations over the count, ones too large to read in passing, and ones a source rewrote in
/// place, whose turn numbers no longer line up with the rows the index holds.
fn reading_now() -> Result<index::Fresh, String> {
    // A settings file this daemon cannot read is a problem for the status card to report, not a reason
    // for a search to fail: the index still answers, and it says nothing was read fresh.
    let Ok(settings) = settings::all() else {
        return Ok(index::Fresh::none());
    };
    let known = index::known()?;
    let mut changed: Vec<(Client, PathBuf, Found, Option<index::Known>)> = Vec::new();
    let mut left: Vec<String> = Vec::new();

    for (client, setting) in settings {
        if setting.path.trim().is_empty() {
            continue;
        }
        let at = PathBuf::from(&setting.path);
        // A store that cannot be listed now is one whose conversations the index still answers for.
        let Ok(found) = client.sessions(&at) else {
            continue;
        };
        for session in found {
            let row = known.get(&(client.name().to_owned(), session.id.clone()));
            match row {
                Some(row) if row.stamp == index::folded_stamp(&at, &session) => continue,
                _ => changed.push((client, at.clone(), session, row.cloned())),
            }
        }
    }

    // The newest first, because that is what somebody searching usually means, and what a store that
    // is being written right now puts new turns into.
    changed.sort_by_key(|(_, _, session, _)| -session.updated);
    let over = changed.len().saturating_sub(FRESH_CHATS);
    changed.truncate(FRESH_CHATS);

    let mut reads = Vec::new();
    let mut turns = 0usize;
    let mut over_turns = 0usize;
    for (client, at, session, row) in changed {
        let base = row.as_ref().map(|row| row.turns).unwrap_or(0);
        // What this read would cover: a conversation the index has never read is all new, and the one
        // that is larger than the cap waits for the walk instead of holding up an answer.
        let whole = row.is_none() || row.as_ref().is_some_and(|row| row.cursor.is_empty());
        if whole && bytes_of(&session) > FRESH_BYTES {
            left.push(format!(
                "One conversation ({} in {}) is too large to read in passing and waits for the index.",
                session.id, client.label()
            ));
            continue;
        }
        let read = match client.messages_from(
            &at,
            &session,
            row.as_ref().map(|row| row.cursor.as_str()),
        ) {
            Ok(read) => read,
            Err(why) => {
                left.push(format!("{} could not be read now: {why}", client.label()));
                continue;
            }
        };
        if turns + read.messages.len() > FRESH_TURNS && !reads.is_empty() {
            over_turns += 1;
            continue;
        }
        if read.restart && row.is_some() {
            // A file the index read was rewritten, so this read is a full read of one file and a
            // continuation of another: the turns cannot be numbered against the index's rows.
            left.push(format!(
                "One conversation ({}) was rewritten since the index read it and waits for the next read.",
                session.id
            ));
            continue;
        }
        turns += read.messages.len();
        reads.push((client, session, read, base, whole));
    }

    if over_turns > 0 {
        left.push(format!(
            "{over_turns} changed conversation{} had more new turns than one answer reads and \
             wait{} for the index's own next read.",
            if over_turns == 1 { "" } else { "s" },
            if over_turns == 1 { "s" } else { "" }
        ));
    }
    if over > 0 {
        left.push(format!(
            "{over} more changed conversation{} wait{} for the index's own next read.",
            if over == 1 { "" } else { "s" },
            if over == 1 { "s" } else { "" }
        ));
    }
    index::fresh(&reads, &left)
}

/// How much text a conversation's files hold, for the sources that keep files.
fn bytes_of(session: &Found) -> u64 {
    crate::source::files_of(session)
        .filter_map(|file| crate::source::text_len(Path::new(file)))
        .sum()
}

/// Ask the index to read itself again, at most hourly.
///
/// A search has just answered without it, so nothing waits on this one: it keeps the index from
/// falling a day behind, which would make every later answer read more of the sources. An hour is
/// long because the index is a convenience and the sources are the truth.
fn index_again_if_due() {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);
    if !start_if_idle_for(EVERY) {
        return;
    }
}

/// Search every indexed turn, and what the sources have said since the index read them.
pub fn search(ctx: &Ctx) -> Result<Out, String> {
    let wanted = wanted(ctx)?;
    let query = ctx.str("query")?;
    let fresh = reading_now()?;
    let hits = index::search(query, &wanted, &fresh)?;
    let shown = hits.iter().map(hit_json).collect::<Vec<Value>>();

    let mut out = json!({
        "query": query,
        "hits": shown,
        "shown": hits.len(),
        "coverage": coverage()?,
        "matching": "All words in the same turn; the last word can be a prefix.",
    });
    if !fresh.note().is_empty() {
        out["fresh"] = json!(fresh.note());
    }
    if hits.is_empty() {
        out["note"] = json!(empty_note()?);
    }
    index_again_if_due();
    Ok(Out::Data(out))
}

/// Find conversations containing every clue, including clues from separate turns.
pub fn find_chats(ctx: &Ctx) -> Result<Out, String> {
    let query = ctx.str("query")?;
    let mut wanted = wanted(ctx)?;
    // Every match is needed to count them, and the grouping below cuts the answer down anyway. What
    // is capped is the answer, not the reading.
    wanted.limit = 0;
    let fresh = reading_now()?;
    let hits = index::find_chats(query, &wanted, &fresh)?;

    let mut order: Vec<(String, String)> = Vec::new();
    let mut grouped: std::collections::HashMap<(String, String), Vec<&index::Hit>> =
        std::collections::HashMap::new();
    for hit in &hits {
        let key = (hit.client.clone(), hit.session.clone());
        if !grouped.contains_key(&key) {
            order.push(key.clone());
        }
        grouped.entry(key).or_default().push(hit);
    }

    let chats: Vec<Value> = order
        .iter()
        .map(|key| {
            let hits = &grouped[key];
            let first = hits[0];
            json!({
                "client": first.client,
                "session": first.session,
                "title": first.title,
                "directory": first.dir,
                "sub": first.sub,
                "matches": hits.len(),
                "when": stamp(first.at),
                "first match": first.snippet,
                "evidence": hits.iter().take(6).map(|hit| json!({
                    "turn": hit.ordinal, "role": hit.role, "excerpt": hit.snippet,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    // `wanted.limit` is the number of conversations a caller asked for, and it was overwritten above
    // to read every match. The cap is applied here, where the thing being capped now exists.
    let asked = limit(ctx, 15, MOST_HITS);
    let mut out = json!({
        "query": query,
        "chats": chats.iter().take(asked).cloned().collect::<Vec<Value>>(),
        "matched": hits.len(),
        "matched_chats": order.len(),
        "coverage": coverage()?,
        "matching": "All words in the same conversation, possibly in separate turns; the last word can be a prefix.",
    });
    if !fresh.note().is_empty() {
        out["fresh"] = json!(fresh.note());
    }
    if order.len() > asked {
        out["note"] = json!(format!(
            "{} conversations matched and {asked} are shown; narrow the search or raise `limit`.",
            order.len()
        ));
    }
    if hits.is_empty() {
        out["note"] = json!(
            "No indexed conversation matched every clue. Try one distinctive word, remove guessed filters, or try another spelling. Check coverage before concluding the conversation is absent."
        );
    }
    index_again_if_due();
    Ok(Out::Data(out))
}

/// One conversation's turns, and what opens it again.
pub fn read_chat(ctx: &Ctx) -> Result<Out, String> {
    let client = client(ctx)?;
    let id = ctx.str("session")?;
    let (found, messages, files) = open(client, id)?;

    let count = match ctx.args.get("count").and_then(Value::as_i64) {
        Some(n) if n > 0 => n as usize,
        _ => DEFAULT_TURNS,
    };
    let chars = match ctx.args.get("chars").and_then(Value::as_i64) {
        Some(n) if n > 0 => n as usize,
        _ => DEFAULT_CHARS,
    };
    // Where the window starts: a turn somebody asked to be shown around, or the first one.
    let from = match (
        ctx.args.get("around").and_then(Value::as_i64),
        ctx.args.get("first").and_then(Value::as_i64),
    ) {
        (Some(around), _) => (around.max(1) as usize).saturating_sub(count / 2).max(1),
        (None, Some(first)) if first > 0 => first as usize,
        _ => 1,
    };

    let title = if found.title.is_empty() {
        id.to_owned()
    } else {
        found.title.clone()
    };
    let mut said = format!("{} - {title}\n", client.label());
    if !found.dir.is_empty() {
        said.push_str(&format!("{}\n", found.dir));
    }
    match files {
        Files::Store => said.push_str(&format!("{}\n", resume_line(client, &found, id))),
        Files::Archive => said.push_str(
            "This conversation is in the archive. These turns come from the search index; restore \
             it on the history page to resume it.\n",
        ),
        Files::Gone => said.push_str(&format!(
            "This conversation's files are no longer in {}'s store. These turns come from the \
             search index, which keeps them, and the conversation cannot be resumed.\n",
            client.label()
        )),
    }
    said.push('\n');

    let total = messages.len();
    if total == 0 {
        said.push_str("There is nothing in this conversation that reads as a turn.\n");
        return Ok(said.into());
    }
    let last = from.saturating_add(count - 1).min(total);
    for (at, message) in messages.iter().enumerate().skip(from - 1).take(count) {
        said.push_str(&format!(
            "[{}] {} {}{}\n",
            at + 1,
            message.role.name(),
            stamp(message.at),
            if message.sub {
                " (an agent inside the conversation)"
            } else {
                ""
            }
        ));
        said.push_str(&trimmed(&message.text, chars));
        said.push_str("\n\n");
    }
    if from > 1 {
        said.push_str(&format!("(turns {} to {last} of {total})\n", from));
    }
    if last < total {
        said.push_str(&format!(
            "(there are {total} turns; ask again with `first: {}` for the next ones)\n",
            last + 1
        ));
    }
    Ok(said.into())
}

/// What changed most recently, which is how somebody finds a conversation they remember the time of.
pub fn list_chats(ctx: &Ctx) -> Result<Out, String> {
    let client = match ctx.opt_str("client") {
        Some(name) => Some(client_named(name)?.name().to_owned()),
        None => None,
    };
    let sub = ctx
        .args
        .get("sub")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let asked = limit(ctx, 20, MOST_HITS);
    let fresh = reading_now()?;
    let chats = index::sessions(client.as_deref(), sub, asked, &fresh)?;
    let mut out = json!({ "chats": chats });
    if !fresh.note().is_empty() {
        out["fresh"] = json!(fresh.note());
    }
    if chats.is_empty() {
        out["note"] = json!(empty_note()?);
    }
    index_again_if_due();
    Ok(out.into())
}

/// The shell command that resumes a conversation in its working directory.
pub fn continue_command(ctx: &Ctx) -> Result<Out, String> {
    let client = client(ctx)?;
    let id = ctx.str("session")?;
    match locate(client, id) {
        Ok((found, _)) => Ok(resume_line(client, &found, id).into()),
        Err(why) => match index::row(client.name(), id)? {
            Some(row) if !row.archived.is_empty() => Err(format!(
                "{id} is in the archive, not on this machine, so {} cannot resume it yet. The \
                 person can restore it on the history page, and this command works after that.",
                client.label()
            )),
            Some(_) => Err(format!(
                "{id} is no longer in {}'s store, so it cannot be resumed. The search index keeps \
                 its turns, and `read_chat` reads them.",
                client.label()
            )),
            None => Err(why),
        },
    }
}

/// Read what has changed since the last time, now, and wait up to `wait` seconds for it.
///
/// A walk over years of history takes a minute, and a client will not hold a call open that long. So
/// the walk happens on a thread of its own, whether it was the daemon's startup walk or one this
/// call started: this waits for it up to `wait` seconds and then answers with what it has reached,
/// leaving it to finish with nobody watching. Calling again is always safe, and a call that arrives
/// while the startup walk is still going waits for that one rather than starting a second.
pub fn refresh_now(ctx: &Ctx) -> Result<Out, String> {
    let wait = ctx.args.get("wait").and_then(Value::as_f64).unwrap_or(60.0);
    if !wait.is_finite() || !(0.0..=60.0).contains(&wait) {
        return Err("`wait` must be between 0 and 60 seconds".to_owned());
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(wait);

    // Claim the walk, or wait for the one the daemon started. Either way a walk is in progress before
    // the wait below begins, so a caller can never be told there was nothing to do about an index
    // that is about to be filled.
    if begin().is_ok() {
        std::thread::spawn(|| {
            let mut nothing = |_line: &str| {};
            let _ = walk(&mut nothing, &|| false);
        });
    }

    while progress().running {
        if ctx.cancelled() || std::time::Instant::now() > deadline {
            let saying = progress().saying.clone();
            return Ok(format!(
                "still reading: {saying}. It carries on with nobody waiting; call `refresh` again to \
                 see where it got to, or read the index as it stands."
            )
            .into());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // The walk that just finished may not have been this call's, and its summary is the answer
    // either way: what is in the index now, and what could not be read.
    let summary = progress().summary.clone();
    let tally = index::counts()?;
    Ok(format!(
        "{}\n{}",
        if summary.is_empty() {
            "the index is as it was; nothing had changed"
        } else {
            &summary
        },
        match tally["turns"].as_i64().unwrap_or(0) {
            0 => "Nothing is indexed, which means no client's history could be read. Check the \
                  paths on the history page."
                .to_owned(),
            turns => format!("{turns} turns are searchable."),
        }
    )
    .into())
}

// ---- the arguments every search shares --------------------------------------------------------------

/// The filters a search was given, read once so both searches agree on what they mean.
fn wanted(ctx: &Ctx) -> Result<Wanted, String> {
    let when = |key: &str| -> Result<Option<i64>, String> {
        match ctx.opt_str(key) {
            None => Ok(None),
            Some(text) => net::tz::parse(text)
                .map(|when| Some(when.instant().unix()))
                .map_err(|e| format!("`{key}`: {e}")),
        }
    };
    Ok(Wanted {
        client: match ctx.opt_str("client") {
            Some(name) => Some(client_named(name)?.name().to_owned()),
            None => None,
        },
        dir: ctx.opt_str("directory").map(str::to_owned),
        since: when("since")?,
        until: when("until")?,
        sub: ctx
            .args
            .get("sub")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        role: match ctx.opt_str("role") {
            Some(name) => Some(
                Role::named(name)
                    .ok_or_else(|| {
                        format!("`{name}` is not a role; they are user, assistant, tool")
                    })?
                    .name()
                    .to_owned(),
            ),
            None => None,
        },
        limit: limit(ctx, DEFAULT_HITS, MOST_HITS),
    })
}

fn limit(ctx: &Ctx, usual: usize, most: usize) -> usize {
    match ctx.args.get("limit").and_then(Value::as_i64) {
        Some(n) if n > 0 => (n as usize).min(most),
        _ => usual,
    }
}

/// A client from the name a caller used, with a sentence naming the four when it is not one.
fn client(ctx: &Ctx) -> Result<Client, String> {
    client_named(ctx.str("client")?)
}

fn client_named(name: &str) -> Result<Client, String> {
    Client::named(name).ok_or_else(|| {
        format!(
            "`{name}` is not a client. The four are {}",
            Client::ALL
                .iter()
                .map(|c| c.name())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

// ---- reading one conversation ----------------------------------------------------------------------

/// Where the turns of one conversation are read from.
enum Files {
    /// Its client's store, which has the newest turns.
    Store,
    /// The index, because the archive holds the files.
    Archive,
    /// The index, because no store has the files any more.
    Gone,
}

/// One conversation, as its own client's store has it right now.
///
/// Read current source metadata so new continuation files and changed paths take effect immediately.
///
/// A conversation that is not in its store is read from the index, which keeps its text. That read
/// needs no network, also when the archive holds the files.
fn open(client: Client, id: &str) -> Result<(Found, Vec<crate::source::Message>, Files), String> {
    let (found, at) = match locate(client, id) {
        Ok(local) => local,
        Err(why) => {
            let Some(row) = index::row(client.name(), id)? else {
                return Err(why);
            };
            let files = if row.archived.is_empty() {
                Files::Gone
            } else {
                Files::Archive
            };
            let found = Found {
                id: id.to_owned(),
                title: row.title,
                dir: row.dir,
                sub: false,
                started: 0,
                updated: 0,
                stamp: String::new(),
                key: String::new(),
            };
            return Ok((found, index::turns(client.name(), id)?, files));
        }
    };
    let read = client.messages(&at, &found)?;
    Ok((found, read.messages, Files::Store))
}

/// One conversation's place in the world: what it is called, where it ran, and where its turns are.
fn locate(client: Client, id: &str) -> Result<(Found, PathBuf), String> {
    let setting = settings::get(client)?;
    if setting.path.trim().is_empty() {
        return Err(format!(
            "{} has no path set, so there is nothing to read. Set one on the history page.",
            client.label()
        ));
    }
    let at = PathBuf::from(&setting.path);

    let found = client
        .sessions(&at)?
        .into_iter()
        .find(|session| session.id == id)
        .ok_or_else(|| {
            format!(
                "there is no conversation {id} in {}'s {}",
                client.label(),
                short(&at)
            )
        })?;
    Ok((found, at))
}

/// A settings path as a person would write it, with their home directory folded back to `~`.
fn short(path: &Path) -> String {
    let full = path.to_string_lossy();
    match std::env::var_os("HOME").map(PathBuf::from) {
        Some(home) => {
            let home = home.to_string_lossy();
            match full.strip_prefix(home.as_ref()) {
                Some(rest) => format!("~{rest}"),
                None => full.into_owned(),
            }
        }
        None => full.into_owned(),
    }
}

/// Build the resume command with its working directory and quoted arguments.
fn resume_line(client: Client, found: &Found, id: &str) -> String {
    let command = client.resume().replace("{id}", &shell_word(id));
    match found.dir.trim() {
        "" => command,
        dir => format!("cd -- {} && {command}", shell_word(dir)),
    }
}

// ---- what a reply looks like -----------------------------------------------------------------------

/// One hit, as it goes on the wire.
fn hit_json(hit: &index::Hit) -> Value {
    let mut out = json!({
        "client": hit.client,
        "session": hit.session,
        "title": hit.title,
        "directory": hit.dir,
        "when": stamp(hit.at),
        "who": hit.role,
        "turn": hit.ordinal + 1,
        "sub": hit.sub,
        "said": hit.snippet,
    });
    if !hit.files.is_empty() {
        out["files"] = json!(hit.files);
    }
    out
}

/// A time as the wall clock it happened on, which is the form this workspace puts on the wire.
fn stamp(unix: i64) -> String {
    net::tz::format(Stamp::from_unix(unix))
}

/// What to say when a search found nothing, which is very often because there is nothing to search.
fn empty_note() -> Result<String, String> {
    Ok(match index::empty()? {
        true => {
            "Nothing has been indexed yet. Call `refresh` and wait for it, or set the clients' \
                 paths on the history page first."
                .to_owned()
        }
        false => {
            "Nothing matched. Fewer words match more than more words do: this looks for turns \
                  holding all of them, with the last one allowed to be unfinished."
                .to_owned()
        }
    })
}

/// Cut one turn down to what a reader needs, and say that it was cut.
fn trimmed(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars {
        return text.to_owned();
    }
    let head: String = text.chars().take(chars).collect();
    format!(
        "{head}\n[... {} characters more; raise `chars` to see them]",
        text.chars().count() - chars
    )
}

/// Quote text that the shell could split or execute.
fn shell_word(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_./-".contains(&c))
    {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\"'\"'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule that keeps the index from falling behind is about how long ago the last walk
    /// finished, not about when a search ran: a search asks for one at most hourly.
    #[test]
    fn a_walk_is_asked_for_at_most_hourly() {
        let hour = std::time::Duration::from_secs(60 * 60);
        let ago = |seconds: u64| {
            std::time::Instant::now().checked_sub(std::time::Duration::from_secs(seconds))
        };
        assert!(due(None, hour), "a daemon that has never walked is due");
        assert!(
            !due(ago(0), hour),
            "a walk that just finished is not due again"
        );
        assert!(!due(ago(60 * 30), hour), "half an hour is not an hour");
        assert!(due(ago(60 * 61), hour), "an hour and a minute is due");
    }
}
