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
  created  TEXT NOT NULL, updated TEXT NOT NULL,
  PRIMARY KEY (kind, sha256));

CREATE TABLE IF NOT EXISTS batch (
  id        TEXT PRIMARY KEY,        -- the provider's id
  provider  TEXT NOT NULL, model TEXT NOT NULL, dialect TEXT NOT NULL,
  submitted TEXT NOT NULL, polled TEXT NOT NULL, closed TEXT,
  problem   TEXT,                    -- the last failed poll, cleared by one that works
  extra     TEXT);                   -- dialect notes, such as OpenAI's file ids
";

/// Run one piece of work against the open connection, opening it on first use.
pub fn with<T>(work: impl FnOnce(&mut Connection) -> rusqlite::Result<T>) -> Result<T, String> {
    let mut guard = mcp::lock(&DB, "the caption table");
    if guard.is_none() {
        let dir = xdg::data("mediacaption")?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        let path = dir.join("captions.sqlite");
        let open = || -> rusqlite::Result<Connection> {
            let conn = Connection::open(&path)?;
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
            conn.busy_timeout(std::time::Duration::from_millis(5000))?;
            conn.execute_batch(SCHEMA)?;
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

/// The providers with open batches, each with its count, for `collect`.
pub fn open_by_provider() -> Result<Vec<(String, i64)>, String> {
    with(|conn| {
        let mut ask = conn
            .prepare("SELECT provider, COUNT(*) FROM batch WHERE closed IS NULL GROUP BY provider")?;
        let rows = ask.query_map((), |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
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
            "INSERT INTO item (kind, sha256, name, state, step, class, error, created, updated)
             VALUES (?1, ?2, ?3, 'failed', ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT (kind, sha256) DO UPDATE SET
               state = 'failed', step = excluded.step, class = excluded.class,
               error = excluded.error, updated = excluded.updated",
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
        let mut ask =
            conn.prepare("SELECT * FROM item WHERE state = ?1 ORDER BY updated ASC")?;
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
