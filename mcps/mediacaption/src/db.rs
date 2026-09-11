//! The caption table: one row per item, one row per batch, and every query the flow needs.
//!
//! All SQL lives here. The rest of the backend speaks in [`Row`]s and named functions, so a state
//! transition is one function with one transaction, and a reviewer reads the schema and the writes
//! in one file. The UI never opens this file's database; it asks the daemon.
//!
//! The caption is data, not cache: once the client deletes its original, this table is the only
//! copy. That is why it lives under `$XDG_DATA_HOME`. Times in the table are UTC in `Stamp::iso`
//! form, which sorts as text; every time on the wire is the local wall clock through `tz::format`.

use std::sync::Mutex;

use mcp::xdg;
use net::Stamp;
use rusqlite::Connection;

/// One connection, opened on first use with a `Result`: a `LazyLock` would panic on a failed open
/// and stay poisoned, and a missing directory is an error to report, not to die on.
static DB: Mutex<Option<Connection>> = Mutex::new(None);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS item (
  kind     TEXT NOT NULL,
  sha256   TEXT NOT NULL,
  name     TEXT NOT NULL,            -- the original file name, for the page
  state    TEXT NOT NULL,            -- prepared | batched | done | failed
  reserved TEXT,                     -- while prepared: the id of the batch call that means to submit it
  batch    TEXT,                     -- batch.id while batched, kept through failed
  expires  TEXT,                     -- while the parts exist: when they were made + 72 h
  model    TEXT,                     -- 'Provider/model' that answered
  caption  TEXT,
  step     TEXT, class TEXT, error TEXT,   -- when failed
  -- what inspect returns, written when the request is made and when the answer arrives
  prompt   TEXT, settings TEXT, parts TEXT,          -- settings and parts as JSON
  provider TEXT, dialect TEXT, model_version TEXT,
  request  TEXT, response TEXT,                      -- JSON, media replaced by {\"part\": name}
  asked    TEXT, answered TEXT,
  -- what happened to this item, kept through a re-prepare, gone with the row
  hits     INTEGER NOT NULL DEFAULT 0,   -- a call found the caption here instead of asking
  asks     INTEGER NOT NULL DEFAULT 0,   -- sent to a model, in line or in a batch
  failures INTEGER NOT NULL DEFAULT 0,   -- ended in `failed`, at any step
  created  TEXT NOT NULL, updated TEXT NOT NULL,
  PRIMARY KEY (kind, sha256));

CREATE TABLE IF NOT EXISTS batch (
  id        TEXT PRIMARY KEY,        -- the provider's id
  provider  TEXT NOT NULL, model TEXT NOT NULL, dialect TEXT NOT NULL,
  submitted TEXT NOT NULL, polled TEXT NOT NULL, closed TEXT,
  problem   TEXT,                    -- the last failed poll, cleared by one that works
  extra     TEXT);                   -- dialect notes, such as OpenAI's file ids
";

/// What a file made by an earlier daemon runs to reach the shape `SCHEMA` describes: one entry per
/// version step, in order. The file's `user_version` says how many it has run already. A fresh file
/// runs none, because `SCHEMA` makes the current shape at once.
const UPGRADES: &[&str] = &[
    // 0 -> 1: the counters
    "ALTER TABLE item ADD COLUMN hits INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE item ADD COLUMN asks INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE item ADD COLUMN failures INTEGER NOT NULL DEFAULT 0;",
];

/// Make the tables, or bring ones made by an earlier daemon up to date, in one transaction. A
/// file from a later daemon is refused: this build cannot know what its rows need.
fn upgrade(conn: &mut Connection) -> Result<(), String> {
    let said = |e: rusqlite::Error| e.to_string();
    let tx = conn.transaction().map_err(said)?;
    let version = tx
        .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
        .map_err(said)? as usize;
    let tables: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
            (),
            |row| row.get(0),
        )
        .map_err(said)?;
    if tables == 0 {
        tx.execute_batch(SCHEMA).map_err(said)?;
    } else if version > UPGRADES.len() {
        return Err(format!(
            "the table is version {version}, and this daemon knows only {}",
            UPGRADES.len()
        ));
    } else {
        for step in &UPGRADES[version..] {
            tx.execute_batch(step).map_err(said)?;
        }
    }
    tx.pragma_update(None, "user_version", UPGRADES.len() as i64)
        .map_err(said)?;
    tx.commit().map_err(said)
}

/// Run one piece of work against the open connection, opening it on first use.
pub fn with<T>(work: impl FnOnce(&mut Connection) -> rusqlite::Result<T>) -> Result<T, String> {
    let mut guard = mcp::lock(&DB, "the caption table");
    if guard.is_none() {
        let dir = xdg::data("mediacaption")?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        let path = dir.join("captions.sqlite");
        let open = || -> Result<Connection, String> {
            let mut conn = Connection::open(&path).map_err(|e| e.to_string())?;
            let tune = || -> rusqlite::Result<()> {
                conn.pragma_update(None, "journal_mode", "WAL")?;
                conn.pragma_update(None, "synchronous", "NORMAL")?;
                conn.busy_timeout(std::time::Duration::from_millis(5000))
            };
            tune().map_err(|e| e.to_string())?;
            upgrade(&mut conn)?;
            Ok(conn)
        };
        *guard = Some(open().map_err(|e| format!("cannot open {}: {e}", path.display()))?);
    }
    work(guard.as_mut().expect("just opened")).map_err(|e| format!("the caption table: {e}"))
}

/// The moment, written the way the table sorts.
pub fn now() -> String {
    Stamp::now().iso()
}

/// How long the parts of one item live, from the moment they are made.
pub const PARTS_HOURS: i64 = 72;

/// When parts made now run out.
pub fn expiry() -> String {
    Stamp::from_unix(Stamp::now().unix() + PARTS_HOURS * 3600).iso()
}

/// One item row, as stored. Absent columns are `None`, never empty text. The whole schema is
/// mapped although the reservation and the times are read only from the batching step on, so the
/// mapping is written once.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct Row {
    pub kind: String,
    pub sha256: String,
    pub name: String,
    pub state: String,
    pub reserved: Option<String>,
    pub batch: Option<String>,
    pub expires: Option<String>,
    pub model: Option<String>,
    pub caption: Option<String>,
    pub step: Option<String>,
    pub class: Option<String>,
    pub error: Option<String>,
    pub prompt: Option<String>,
    pub settings: Option<String>,
    pub parts: Option<String>,
    pub provider: Option<String>,
    pub dialect: Option<String>,
    pub model_version: Option<String>,
    pub request: Option<String>,
    pub response: Option<String>,
    pub asked: Option<String>,
    pub answered: Option<String>,
    pub hits: i64,
    pub asks: i64,
    pub failures: i64,
    pub created: String,
    pub updated: String,
}

fn read_row(row: &rusqlite::Row) -> rusqlite::Result<Row> {
    Ok(Row {
        kind: row.get("kind")?,
        sha256: row.get("sha256")?,
        name: row.get("name")?,
        state: row.get("state")?,
        reserved: row.get("reserved")?,
        batch: row.get("batch")?,
        expires: row.get("expires")?,
        model: row.get("model")?,
        caption: row.get("caption")?,
        step: row.get("step")?,
        class: row.get("class")?,
        error: row.get("error")?,
        prompt: row.get("prompt")?,
        settings: row.get("settings")?,
        parts: row.get("parts")?,
        provider: row.get("provider")?,
        dialect: row.get("dialect")?,
        model_version: row.get("model_version")?,
        request: row.get("request")?,
        response: row.get("response")?,
        asked: row.get("asked")?,
        answered: row.get("answered")?,
        hits: row.get("hits")?,
        asks: row.get("asks")?,
        failures: row.get("failures")?,
        created: row.get("created")?,
        updated: row.get("updated")?,
    })
}

/// The row for one item, or `None` when the daemon has never seen it.
pub fn item(kind: &str, sha256: &str) -> Result<Option<Row>, String> {
    with(|conn| {
        conn.query_row(
            "SELECT * FROM item WHERE kind = ?1 AND sha256 = ?2",
            (kind, sha256),
            read_row,
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })
    })
}

/// How many items are in each state, for the status card.
pub fn counts() -> Result<mcp::Value, String> {
    with(|conn| {
        let mut out = mcp::json!({ "prepared": 0, "batched": 0, "done": 0, "failed": 0 });
        let mut ask = conn.prepare("SELECT state, COUNT(*) FROM item GROUP BY state")?;
        let mut rows = ask.query(())?;
        while let Some(row) = rows.next()? {
            let state: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            out[state] = mcp::json!(count);
        }
        Ok(out)
    })
}

/// The three counters summed over every row, for the status card.
pub fn totals() -> Result<mcp::Value, String> {
    with(|conn| {
        conn.query_row(
            "SELECT COALESCE(SUM(hits), 0), COALESCE(SUM(asks), 0), COALESCE(SUM(failures), 0)
             FROM item",
            (),
            |row| {
                Ok(mcp::json!({
                    "hits": row.get::<_, i64>(0)?,
                    "asks": row.get::<_, i64>(1)?,
                    "failures": row.get::<_, i64>(2)?,
                }))
            },
        )
    })
}

/// A call found this caption in the table instead of asking for it: count it. `updated` stays as
/// it is, so the listings that sort by it still say when the caption last changed.
pub fn hit(kind: &str, sha256: &str) -> Result<(), String> {
    with(|conn| {
        conn.execute(
            "UPDATE item SET hits = hits + 1 WHERE kind = ?1 AND sha256 = ?2",
            (kind, sha256),
        )?;
        Ok(())
    })
}

/// How many batches are still open, over every provider.
pub fn open_batches() -> Result<i64, String> {
    with(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM batch WHERE closed IS NULL",
            (),
            |row| row.get(0),
        )
    })
}

/// How many batches `provider` (the stored spelling) still has open. `remove_provider` refuses
/// while this is not zero.
pub fn open_batches_of(provider: &str) -> Result<i64, String> {
    with(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM batch WHERE closed IS NULL AND provider = ?1",
            (provider,),
            |row| row.get(0),
        )
    })
}

/// The parts directory is complete: write the row that says so. An earlier row for the same item
/// starts over, its failure and record columns cleared, but its `created` kept.
pub fn insert_prepared(
    kind: &str,
    sha256: &str,
    name: &str,
    prompt: &str,
    settings: &str,
    parts: &str,
) -> Result<String, String> {
    let expires = expiry();
    with(|conn| {
        conn.execute(
            "INSERT INTO item (kind, sha256, name, state, expires, prompt, settings, parts, created, updated)
             VALUES (?1, ?2, ?3, 'prepared', ?4, ?5, ?6, ?7, ?8, ?8)
             ON CONFLICT (kind, sha256) DO UPDATE SET
               name = excluded.name, state = 'prepared', reserved = NULL, batch = NULL,
               expires = excluded.expires, model = NULL, caption = NULL,
               step = NULL, class = NULL, error = NULL,
               prompt = excluded.prompt, settings = excluded.settings, parts = excluded.parts,
               provider = NULL, dialect = NULL, model_version = NULL,
               request = NULL, response = NULL, asked = NULL, answered = NULL,
               updated = excluded.updated",
            (kind, sha256, name, &expires, prompt, settings, parts, now()),
        )?;
        Ok(expires.clone())
    })
}

/// Record a failure on an item, making the row when there is none. What the row already holds -
/// the parts, the expiry, the record columns - stays, because a failure never deletes parts.
pub fn record_failure(
    kind: &str,
    sha256: &str,
    name: &str,
    step: &str,
    class: &str,
    error: &str,
) -> Result<(), String> {
    with(|conn| {
        conn.execute(
            "INSERT INTO item (kind, sha256, name, state, step, class, error, failures,
                               created, updated)
             VALUES (?1, ?2, ?3, 'failed', ?4, ?5, ?6, 1, ?7, ?7)
             ON CONFLICT (kind, sha256) DO UPDATE SET
               state = 'failed', step = excluded.step, class = excluded.class,
               error = excluded.error, failures = failures + 1, updated = excluded.updated",
            (kind, sha256, name, step, class, error, now()),
        )?;
        Ok(())
    })
}

/// Delete one item's row. True when there was one.
pub fn delete_item(kind: &str, sha256: &str) -> Result<bool, String> {
    with(|conn| {
        let gone = conn.execute(
            "DELETE FROM item WHERE kind = ?1 AND sha256 = ?2",
            (kind, sha256),
        )?;
        Ok(gone > 0)
    })
}

/// The parts are gone: clear `expires`, whoever carried the deletion out.
pub fn parts_gone(kind: &str, sha256: &str) -> Result<(), String> {
    with(|conn| {
        conn.execute(
            "UPDATE item SET expires = NULL, updated = ?3 WHERE kind = ?1 AND sha256 = ?2",
            (kind, sha256, now()),
        )?;
        Ok(())
    })
}

/// Every item in `state`, oldest first, for `list_work`.
pub fn in_state(state: &str) -> Result<Vec<Row>, String> {
    with(|conn| {
        let mut ask = conn.prepare("SELECT * FROM item WHERE state = ?1 ORDER BY updated ASC")?;
        let rows = ask.query_map((state,), read_row)?;
        rows.collect()
    })
}

/// The most recently finished item, for `list_work`.
pub fn last_done() -> Result<Option<Row>, String> {
    with(|conn| {
        conn.query_row(
            "SELECT * FROM item WHERE state = 'done' ORDER BY updated DESC LIMIT 1",
            (),
            read_row,
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })
    })
}

// ---- the batch table, and the writes the flow makes ------------------------------------------------

/// One batch row: a submission at a provider, open until `closed`. The model and dialect columns
/// are mapped although nothing reads them back yet: the row is the record a person may need.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct BatchRow {
    pub id: String,
    pub provider: String,
    pub model: String,
    pub dialect: String,
    pub submitted: String,
    pub polled: String,
    pub closed: Option<String>,
    pub problem: Option<String>,
}

fn read_batch(row: &rusqlite::Row) -> rusqlite::Result<BatchRow> {
    Ok(BatchRow {
        id: row.get("id")?,
        provider: row.get("provider")?,
        model: row.get("model")?,
        dialect: row.get("dialect")?,
        submitted: row.get("submitted")?,
        polled: row.get("polled")?,
        closed: row.get("closed")?,
        problem: row.get("problem")?,
    })
}

/// Every open batch, over every provider.
pub fn open_batch_rows() -> Result<Vec<BatchRow>, String> {
    with(|conn| {
        let mut ask = conn.prepare("SELECT * FROM batch WHERE closed IS NULL")?;
        let rows = ask.query_map((), read_batch)?;
        rows.collect()
    })
}

/// The open batches of one provider, by its stored spelling.
pub fn open_of(provider: &str) -> Result<Vec<BatchRow>, String> {
    with(|conn| {
        let mut ask = conn.prepare("SELECT * FROM batch WHERE closed IS NULL AND provider = ?1")?;
        let rows = ask.query_map((provider,), read_batch)?;
        rows.collect()
    })
}

/// One batch by its id.
pub fn batch_row(id: &str) -> Result<Option<BatchRow>, String> {
    with(|conn| {
        conn.query_row("SELECT * FROM batch WHERE id = ?1", (id,), read_batch)
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })
    })
}

/// A poll asked and the provider answered: the batch is still running.
pub fn polled_fine(id: &str) -> Result<(), String> {
    with(|conn| {
        conn.execute(
            "UPDATE batch SET polled = ?2, problem = NULL WHERE id = ?1",
            (id, now()),
        )?;
        Ok(())
    })
}

/// A poll failed, or found a word it does not know: the batch stays open and carries the problem,
/// so a person sees a bad key on the card, and the next working poll clears it.
pub fn poll_problem(id: &str, problem: &str) -> Result<(), String> {
    with(|conn| {
        conn.execute(
            "UPDATE batch SET polled = ?2, problem = ?3 WHERE id = ?1",
            (id, now(), problem),
        )?;
        Ok(())
    })
}

/// The whole poll of one provider failed before any batch was asked about.
pub fn poll_problem_all(provider: &str, problem: &str) -> Result<(), String> {
    with(|conn| {
        conn.execute(
            "UPDATE batch SET polled = ?2, problem = ?3 WHERE provider = ?1 AND closed IS NULL",
            (provider, now(), problem),
        )?;
        Ok(())
    })
}

/// Mark a row as meant for `call`'s submission. The row keeps its state; the submit step re-reads
/// the reservation under the claim, which is what stops an item being paid for twice.
pub fn reserve(kind: &str, sha256: &str, call: &str) -> Result<(), String> {
    with(|conn| {
        conn.execute(
            "UPDATE item SET reserved = ?3, updated = ?4 WHERE kind = ?1 AND sha256 = ?2",
            (kind, sha256, call, now()),
        )?;
        Ok(())
    })
}

/// Take a reservation away: a `caption` call means to ask now, and the batch call that reserved
/// the row will find it gone at submit time and skip it.
pub fn take_reservation(kind: &str, sha256: &str) -> Result<(), String> {
    with(|conn| {
        conn.execute(
            "UPDATE item SET reserved = NULL, updated = ?3 WHERE kind = ?1 AND sha256 = ?2",
            (kind, sha256, now()),
        )?;
        Ok(())
    })
}

/// The request is about to go out: record who is asked and with what, so `inspect` can answer
/// even for an attempt that fails. Clears the previous attempt's answer columns.
pub fn asked(
    kind: &str,
    sha256: &str,
    provider: &str,
    dialect: &str,
    model: &str,
    prompt: &str,
    request: &str,
) -> Result<(), String> {
    with(|conn| {
        conn.execute(
            "UPDATE item SET provider = ?3, dialect = ?4, model = ?5, prompt = ?6, request = ?7,
                             asked = ?8, answered = NULL, response = NULL, model_version = NULL,
                             asks = asks + 1, updated = ?8
             WHERE kind = ?1 AND sha256 = ?2",
            (
                kind,
                sha256,
                provider,
                dialect,
                model,
                prompt,
                request,
                now(),
            ),
        )?;
        Ok(())
    })
}

/// The caption landed: the one write that ends an item well. The parts directory is deleted by
/// the caller after this commits.
pub fn done_item(
    kind: &str,
    sha256: &str,
    caption: &str,
    model_version: Option<&str>,
    response: &str,
) -> Result<(), String> {
    with(|conn| {
        conn.execute(
            "UPDATE item SET state = 'done', caption = ?3, model_version = ?4, response = ?5,
                             answered = ?6, expires = NULL, reserved = NULL,
                             step = NULL, class = NULL, error = NULL, updated = ?6
             WHERE kind = ?1 AND sha256 = ?2",
            (kind, sha256, caption, model_version, response, now()),
        )?;
        Ok(())
    })
}

/// The interactive ask failed: record it, with the moment the failure came back.
pub fn ask_failed(
    kind: &str,
    sha256: &str,
    class: &str,
    error: &str,
    response: Option<&str>,
) -> Result<(), String> {
    with(|conn| {
        // The provider's answer is kept where there was one, for the same reason a caption keeps
        // its own: `inspect` is where a person looks to see what really came back, and a refusal
        // is exactly the answer worth reading. `COALESCE` leaves an earlier one alone when this
        // failure carries none.
        conn.execute(
            "UPDATE item SET state = 'failed', step = 'ask', class = ?3, error = ?4,
                             response = COALESCE(?6, response),
                             answered = ?5, failures = failures + 1, updated = ?5
             WHERE kind = ?1 AND sha256 = ?2",
            (kind, sha256, class, error, now(), response),
        )?;
        Ok(())
    })
}

/// One provider batch went out: the batch row and its items, in one transaction, right after the
/// provider's reply. `polled` starts at the submit time, so the 60 s rule holds from the start.
pub fn submitted(
    id: &str,
    provider: &str,
    model: &str,
    dialect: &str,
    items: &[(String, String, String, String)],
) -> Result<(), String> {
    let full = format!("{provider}/{model}");
    with(|conn| {
        let moment = now();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO batch (id, provider, model, dialect, submitted, polled)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            (id, provider, model, dialect, &moment),
        )?;
        for (kind, sha256, prompt, request) in items {
            tx.execute(
                "UPDATE item SET state = 'batched', batch = ?3, reserved = NULL,
                                 provider = ?4, dialect = ?5, model = ?6,
                                 prompt = ?7, request = ?8, asked = ?9,
                                 answered = NULL, response = NULL, model_version = NULL,
                                 step = NULL, class = NULL, error = NULL,
                                 asks = asks + 1, updated = ?9
                 WHERE kind = ?1 AND sha256 = ?2",
                (
                    kind, sha256, id, provider, dialect, &full, prompt, request, &moment,
                ),
            )?;
        }
        tx.commit()?;
        Ok(())
    })
}

/// Close a batch and fail what was still waiting on it: the provider no longer knows it, or
/// refused it as a whole.
pub fn close_batch_failing_items(
    id: &str,
    step: &str,
    class: &str,
    error: &str,
) -> Result<(), String> {
    with(|conn| {
        let moment = now();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE item SET state = 'failed', step = ?2, class = ?3, error = ?4,
                             answered = ?5, failures = failures + 1, updated = ?5
             WHERE batch = ?1 AND state = 'batched'",
            (id, step, class, error, &moment),
        )?;
        tx.execute(
            "UPDATE batch SET closed = ?2, polled = ?2, problem = NULL WHERE id = ?1",
            (id, &moment),
        )?;
        tx.commit()?;
        Ok(())
    })
}

/// Collect one ended batch: every answered item becomes done, every reported error failed at
/// collect, everything the provider did not mention failed transient, and the batch closes - one
/// transaction. A row already `done` is left as it is: a `caption` call answered it meanwhile.
/// Returns the items whose parts the caller deletes after this commit.
#[allow(clippy::type_complexity)]
pub fn collect(
    id: &str,
    done: &[(String, String, String, Option<String>, String)],
    failed: &[(String, String, &'static str, String)],
) -> Result<Vec<(String, String)>, String> {
    with(|conn| {
        let moment = now();
        let mut finished = Vec::new();
        let tx = conn.transaction()?;
        for (kind, sha256, caption, model_version, response) in done {
            let landed = tx.execute(
                "UPDATE item SET state = 'done', caption = ?3, model_version = ?4,
                                 response = ?5, answered = ?6, expires = NULL, reserved = NULL,
                                 step = NULL, class = NULL, error = NULL, updated = ?6
                 WHERE kind = ?1 AND sha256 = ?2 AND batch = ?7 AND state = 'batched'",
                (kind, sha256, caption, model_version, response, &moment, id),
            )?;
            if landed > 0 {
                finished.push((kind.clone(), sha256.clone()));
            }
        }
        for (kind, sha256, class, error) in failed {
            tx.execute(
                "UPDATE item SET state = 'failed', step = 'collect', class = ?3, error = ?4,
                                 answered = ?5, failures = failures + 1, updated = ?5
                 WHERE kind = ?1 AND sha256 = ?2 AND batch = ?6 AND state = 'batched'",
                (kind, sha256, class, error, &moment, id),
            )?;
        }
        tx.execute(
            "UPDATE item SET state = 'failed', step = 'collect', class = 'transient',
                             error = 'the provider did not answer this item',
                             answered = ?2, failures = failures + 1, updated = ?2
             WHERE batch = ?1 AND state = 'batched'",
            (id, &moment),
        )?;
        tx.execute(
            "UPDATE batch SET closed = ?2, polled = ?2, problem = NULL WHERE id = ?1",
            (id, &moment),
        )?;
        tx.commit()?;
        Ok(finished)
    })
}
