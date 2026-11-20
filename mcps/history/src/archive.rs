//! The archive: old conversations move from the clients' local stores to an rclone destination, and
//! stay searchable from the index.
//!
//! Each client has two stores. The client writes its local store, and only this module writes the
//! archive. The archive keeps each client's own files under one folder per client, in the client's
//! own directory layout, so the readers in `crate::source` read an archived conversation unchanged:
//!
//! ```text
//! <destination>/claude/<project>/<id>.jsonl        and the <id>/ folder beside it
//! <destination>/codex/<year>/<month>/<day>/rollout-*.jsonl
//! <destination>/agy/conversations/<id>.db          and brain/<id>/
//! <destination>/opencode/<id>.db                   one root conversation and its children
//! ```
//!
//! There is no manifest. The index records which files each archived conversation has, and the
//! listing of the destination is what [`recover`] compares with it.
//!
//! The walk in `crate::work` calls [`run`] after the index is current. A conversation moves in this
//! order, so that a crash between two steps loses nothing:
//!
//! 1. copy its files with `rclone copy`, and compare hashes on both sides with `rclone check`;
//! 2. mark it as archived in the index;
//! 3. read its change marker again, and give up if it changed while it was copied;
//! 4. remove the local copy.
//!
//! A conversation that is marked but still local is local: the local copy wins, and the next walk
//! finishes the move when the conversation is still due. A conversation that `restore_chat` brought
//! back counts as changed at that moment, so it stays local for [`QUIET`] even though its files keep
//! their old times.
//!
//! We call `rclone` and never write through the `~/gdrive` mount. That mount keeps a written file in
//! its local cache for days and uploads it later, so a delete after such a write frees nothing, and
//! it can run before the upload ends.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use mcp::{Value, json};

use crate::index;
use crate::settings;
use crate::source::{Client, Found, file_stamp, files_of, opencode};

/// The settings file, in the settings directory beside `clients.json`.
const FILE: &str = "archive.json";

/// A conversation that changed more recently than this is never moved, whatever the limits say.
/// It keeps a conversation that somebody resumed yesterday, or one that a client is still writing,
/// on this machine.
const QUIET: i64 = 7 * 24 * 60 * 60;

/// The defaults the page shows before anybody saves: a month, and 2.5 GB per client.
const OLDER_THAN_DAYS: u64 = 30;
const MOST_PER_CLIENT: u64 = 2_684_354_560;

/// How long one rclone call may take before it is stopped. A conversation is at most a few hundred
/// megabytes, and a slow upload moves that in minutes.
const RCLONE_LIMIT: Duration = Duration::from_secs(30 * 60);
/// How long a client's own delete command may take.
const DELETE_LIMIT: Duration = Duration::from_secs(2 * 60);

// ---- settings --------------------------------------------------------------------------------------

/// What a person chose on the page.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Whether the walk moves anything. Off until the person turns it on.
    pub on: bool,
    /// Where the archive is, as rclone names it: `gdrive:Backups/agent-transcripts`, or a local path.
    pub destination: String,
    pub older_than_days: u64,
    pub most_per_client: u64,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            on: false,
            destination: String::new(),
            older_than_days: OLDER_THAN_DAYS,
            most_per_client: MOST_PER_CLIENT,
        }
    }
}

/// The settings as saved, or the defaults when nothing is saved yet.
pub fn settings() -> Result<Settings, String> {
    let Some(file) = mcp::store::load(&settings::directory()?, FILE)? else {
        return Ok(Settings::default());
    };
    read(&file)
}

fn read(file: &Value) -> Result<Settings, String> {
    let usual = Settings::default();
    let number = |key: &str, fallback: u64| -> Result<u64, String> {
        match file.get(key) {
            None | Some(Value::Null) => Ok(fallback),
            Some(value) => value
                .as_u64()
                .ok_or_else(|| format!("{FILE}: `{key}` must be a whole number")),
        }
    };
    let settings = Settings {
        on: match file.get("on") {
            None => false,
            Some(Value::Bool(on)) => *on,
            Some(_) => return Err(format!("{FILE}: `on` must be true or false")),
        },
        destination: match file.get("destination") {
            None => String::new(),
            Some(Value::String(text)) => text.trim().to_owned(),
            Some(_) => return Err(format!("{FILE}: `destination` must be text")),
        },
        older_than_days: number("older_than_days", usual.older_than_days)?,
        most_per_client: number("most_per_client", usual.most_per_client)?,
    };
    if settings.on && settings.destination.is_empty() {
        return Err(format!("{FILE}: the archive is on but has no destination"));
    }
    Ok(settings)
}

/// Save what the page sent. Fields that are not given keep their saved values.
pub fn set(args: &Value) -> Result<String, String> {
    let saved = mcp::store::update(&settings::directory()?, FILE, |file| {
        if file.is_null() {
            *file = json!({});
        }
        for key in ["on", "destination", "older_than_days", "most_per_client"] {
            if let Some(value) = args.get(key).filter(|v| !v.is_null()) {
                file[key] = value.clone();
            }
        }
        let settings = read(file)?;
        if settings.older_than_days == 0 {
            return Err("`older_than_days` must be at least 1".to_owned());
        }
        Ok(settings)
    })?;
    Ok(match (saved.on, saved.destination.as_str()) {
        (true, destination) => format!(
            "The archive is on. Conversations older than {} days, and the oldest ones of a client \
             over {}, move to {destination} at the next read.",
            saved.older_than_days,
            index::readable(saved.most_per_client)
        ),
        (false, "") => "The archive is off and has no destination yet.".to_owned(),
        (false, destination) => format!(
            "The archive is off. Its destination is {destination}; nothing moves until it is on."
        ),
    })
}

// ---- one conversation on disk ----------------------------------------------------------------------

/// The files of one conversation, ready to copy.
#[derive(Debug, Clone)]
struct Unit {
    /// The local directory that maps to `<destination>/<client>`.
    root: PathBuf,
    /// The conversation's files, relative to `root` and to the client's folder in the archive.
    files: Vec<String>,
    /// The conversations this unit holds: one, or for OpenCode a root and its children.
    ids: Vec<String>,
}

/// The local directory that maps to the client's folder in the archive.
fn root(client: Client, store: &Path) -> Result<PathBuf, String> {
    match client {
        Client::Claude | Client::Codex => Ok(store.to_path_buf()),
        // Agy keeps `conversations/` and `brain/` side by side, and both belong to a conversation.
        Client::Agy => store
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| format!("{} has no parent directory", store.display())),
        Client::Opencode => Ok(outgoing()?),
    }
}

/// Where OpenCode conversations are written out before they are copied.
fn outgoing() -> Result<PathBuf, String> {
    Ok(mcp::xdg::cache("history")?.join("outgoing/opencode"))
}

/// The files of one conversation. This writes nothing: for OpenCode, the one file it names is
/// written by [`move_one`] after the change marker is read.
fn unit(client: Client, store: &Path, found: &Found) -> Result<Unit, String> {
    let root = root(client, store)?;
    let (files, ids) = match client {
        Client::Opencode => (
            vec![root.join(format!("{}.db", found.id))],
            opencode::tree(store, &found.id)?,
        ),
        _ => (files(client, store, &root, found)?, vec![found.id.clone()]),
    };
    Ok(Unit {
        files: relative(&root, &files)?,
        root,
        ids,
    })
}

/// The local files of one conversation, for the three clients that keep files.
fn files(client: Client, store: &Path, root: &Path, found: &Found) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    match client {
        Client::Claude => {
            for file in files_of(found) {
                let file = PathBuf::from(file);
                // Claude Code keeps a conversation's subagents and long tool output in a folder
                // named like the transcript.
                every_file(&file.with_extension(""), &mut files)?;
                files.push(file);
            }
        }
        Client::Codex => files.extend(files_of(found).map(PathBuf::from)),
        Client::Agy => {
            let db = store.join(format!("{}.db", found.id));
            for extra in ["-wal", "-shm"] {
                let side = PathBuf::from(format!("{}{extra}", db.display()));
                if side.is_file() {
                    files.push(side);
                }
            }
            files.push(db);
            every_file(&root.join("brain").join(&found.id), &mut files)?;
        }
        Client::Opencode => unreachable!("an OpenCode conversation has no files of its own"),
    }
    Ok(files)
}

/// The same paths, relative to `root`, sorted and without repeats.
fn relative(root: &Path, files: &[PathBuf]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for file in files {
        let rel = file
            .strip_prefix(root)
            .map_err(|_| format!("{} is outside {}", file.display(), root.display()))?;
        out.push(rel.to_string_lossy().into_owned());
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Every file under `dir`, at any depth. Nothing when `dir` is not there.
fn every_file(dir: &Path, into: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => return Ok(()),
        Err(e) => return Err(format!("cannot read {}: {e}", dir.display())),
    };
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.is_dir() {
            every_file(&path, into)?;
        } else {
            into.push(path);
        }
    }
    Ok(())
}

/// What says whether a conversation changed: the file markers for the clients that keep files, and
/// OpenCode's own change times for OpenCode.
fn stamp(client: Client, store: &Path, unit: &Unit) -> Result<String, String> {
    match client {
        Client::Opencode => opencode::changed(store, &unit.ids),
        _ => Ok(unit
            .files
            .iter()
            .map(|file| file_stamp(&unit.root.join(file)))
            .collect::<Vec<_>>()
            .join(",")),
    }
}

/// Remove the local copy of a conversation that the archive now holds.
///
/// For the clients that keep files, these are exactly the files that were copied and checked.
/// OpenCode removes its own rows, because History never writes OpenCode's database.
fn remove(client: Client, unit: &Unit) -> Result<(), String> {
    if client == Client::Opencode {
        let mut command = Command::new("opencode");
        command.args(["session", "delete", &unit.ids[0]]);
        bounded(command, DELETE_LIMIT)?;
        return Ok(());
    }
    let mut dirs: HashSet<PathBuf> = HashSet::new();
    for file in &unit.files {
        let path = unit.root.join(file);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot remove {}: {e}", path.display())),
        }
        let mut dir = path.parent();
        while let Some(at) = dir {
            // Directories two or more levels below the root belong to one conversation, such as
            // a Claude Code `<id>/` folder or a Codex day. The level below the root is a project,
            // a year, or Agy's `brain/`, and stays.
            match at.strip_prefix(&unit.root) {
                Ok(rel) if rel.components().count() >= 2 => {
                    dirs.insert(at.to_path_buf());
                }
                _ => break,
            }
            dir = at.parent();
        }
    }
    let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
    // The deepest first, so a parent is empty by the time it is tried.
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    for dir in dirs {
        remove_empty(&dir);
    }
    Ok(())
}

/// Remove `dir` when it holds only empty directories. Agy keeps empty folders such as `scratch/`
/// in a conversation's `brain/<id>/`. No file names them, so they would stay behind and keep the
/// conversation's folder. A directory that still holds a file is somebody else's, and stays.
fn remove_empty(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            // `file_type` does not follow a link, so a link to a directory stays.
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                remove_empty(&entry.path());
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// The Agy databases that some process holds open now. Agy keeps a conversation's database open
/// while it runs that conversation, and such a conversation is in use, whatever its age.
fn held_open(under: &Path) -> HashSet<PathBuf> {
    let mut open = HashSet::new();
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return open;
    };
    for process in processes.flatten() {
        let Ok(fds) = std::fs::read_dir(process.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(target) = std::fs::read_link(fd.path())
                && target.starts_with(under)
            {
                open.insert(target);
            }
        }
    }
    open
}

// ---- what is due -----------------------------------------------------------------------------------

/// One conversation that the rules say should move.
#[derive(Debug, Clone)]
pub struct Due {
    pub client: Client,
    pub store: PathBuf,
    pub found: Found,
    /// When its last turn was.
    pub updated: i64,
    /// What moving it frees.
    pub bytes: u64,
    /// Which rule made it due.
    pub why: &'static str,
}

/// One client's part of a plan.
#[derive(Debug, Default, Clone)]
pub struct Share {
    /// What the client holds locally, by the measure the size rule uses.
    pub held: u64,
    pub due: Vec<Due>,
    /// Conversations that would be due but wait: the index is behind, or they changed recently.
    pub waiting: usize,
}

/// Each client with a store, and its share of a plan or the reason it has none.
pub type Plan = Vec<(Client, Result<Share, String>)>;

/// What the rules say should move now, by client. Writes nothing.
pub fn plan(settings: &Settings) -> Result<Plan, String> {
    let known = index::known()?;
    let now = index::now();
    let mut out = Vec::new();
    for (client, setting) in settings::all()? {
        if setting.path.trim().is_empty() {
            continue;
        }
        let store = PathBuf::from(&setting.path);
        out.push((client, share(client, &store, &known, settings, now)));
    }
    Ok(out)
}

fn share(
    client: Client,
    store: &Path,
    known: &HashMap<(String, String), index::Known>,
    settings: &Settings,
    now: i64,
) -> Result<Share, String> {
    let found = client.sessions(store)?;
    let sizes = sizes(client, store, &found)?;
    let old = now - (settings.older_than_days as i64) * 24 * 60 * 60;

    let mut share = Share::default();
    let mut candidates: Vec<Due> = Vec::new();
    for session in found {
        // An OpenCode child moves with its root and is counted there.
        if client == Client::Opencode && session.sub {
            continue;
        }
        let bytes = sizes.get(&session.id).copied().unwrap_or(0);
        share.held += bytes;
        let row = known.get(&(client.name().to_owned(), session.id.clone()));
        let updated = session.updated.max(row.map_or(0, |row| row.updated));
        // A restored file keeps its old times, and Agy keeps its old summary row, so a restored
        // conversation counts as changed when it came back. Otherwise the next walk would move it out
        // again before the person resumed it.
        let restored = row.map_or(0, |row| row.restored);
        if updated.max(restored) > now - QUIET {
            continue;
        }
        // Only a conversation the index holds as it is now may leave: its text is what stays
        // searchable after the move.
        let current = row.is_some_and(|row| row.stamp == index::folded_stamp(store, &session));
        let why = if updated < old { "older" } else { "size" };
        if !current {
            if why == "older" {
                share.waiting += 1;
            }
            continue;
        }
        candidates.push(Due {
            client,
            store: store.to_path_buf(),
            found: session,
            updated,
            bytes,
            why,
        });
    }

    candidates.sort_by_key(|due| due.updated);
    let mut left = share.held;
    for due in candidates {
        if due.why == "older" || left > settings.most_per_client {
            left = left.saturating_sub(due.bytes);
            share.due.push(due);
        }
    }
    Ok(share)
}

/// What each conversation of one client frees when it moves. For OpenCode, a root counts its
/// children too.
fn sizes(client: Client, store: &Path, found: &[Found]) -> Result<HashMap<String, u64>, String> {
    if client == Client::Opencode {
        let rows = opencode::sizes(store)?;
        let mut out: HashMap<String, u64> = HashMap::new();
        for (id, (_, bytes)) in &rows {
            // Climb to the root, and count this conversation's bytes there.
            let mut at = id.as_str();
            let mut steps = 0;
            while let Some((parent, _)) = rows.get(at) {
                if parent.is_empty() || !rows.contains_key(parent.as_str()) || steps > 64 {
                    break;
                }
                at = parent;
                steps += 1;
            }
            *out.entry(at.to_owned()).or_default() += bytes;
        }
        return Ok(out);
    }
    let root = root(client, store)?;
    let mut out = HashMap::new();
    for session in found {
        let bytes = files(client, store, &root, session)?
            .iter()
            .filter_map(|file| std::fs::metadata(file).ok())
            .map(|meta| meta.len())
            .sum();
        out.insert(session.id.clone(), bytes);
    }
    Ok(out)
}

// ---- moving ----------------------------------------------------------------------------------------

/// What one archive run did.
#[derive(Debug, Default, Clone)]
pub struct Tally {
    pub moved: usize,
    pub freed: u64,
    /// Archived conversations read back from the archive because the index did not have them.
    pub recovered: usize,
    pub trouble: Vec<String>,
}

/// The last run, for the status card.
#[derive(Debug, Default, Clone)]
struct Last {
    at: i64,
    tally: Tally,
    /// What the run did not do because the archive is off, or why it did not run.
    note: String,
}

static LAST: LazyLock<Mutex<Last>> = LazyLock::new(|| Mutex::new(Last::default()));

/// The destination whose files the index last read back completely, or empty.
static READ_BACK: Mutex<String> = Mutex::new(String::new());

/// Move what is due, and read back what the index lacks. The walk calls this after the index is
/// current, on its own thread.
pub fn run(report: &mut dyn FnMut(&str), cancelled: &dyn Fn() -> bool) -> Tally {
    let mut tally = Tally::default();
    let settings = match settings() {
        Ok(settings) => settings,
        Err(why) => {
            tally.trouble.push(why);
            remember(&tally, "");
            return tally;
        }
    };
    if settings.destination.is_empty() {
        remember(&tally, "The archive has no destination.");
        return tally;
    }

    // Reading the archive back lists the whole destination, which is a network call. The index keeps
    // what it read back, so this runs once per destination: on the first walk, and after the
    // destination changed. A read back that met a fault runs again on the next walk.
    if *mcp::lock(&READ_BACK, "the destination read back") != settings.destination {
        let faults = tally.trouble.len();
        recover(&settings, report, cancelled, &mut tally);
        if tally.trouble.len() == faults && !cancelled() {
            *mcp::lock(&READ_BACK, "the destination read back") = settings.destination.clone();
        }
    }
    if !settings.on {
        remember(&tally, "The archive is off.");
        return tally;
    }

    let plan = match plan(&settings) {
        Ok(plan) => plan,
        Err(why) => {
            tally.trouble.push(why);
            remember(&tally, "");
            return tally;
        }
    };
    for (client, share) in plan {
        let share = match share {
            Ok(share) => share,
            Err(why) => {
                tally.trouble.push(format!("{}: {why}", client.label()));
                continue;
            }
        };
        let open = match client {
            Client::Agy => share
                .due
                .first()
                .and_then(|due| due.store.parent().map(held_open))
                .unwrap_or_default(),
            _ => HashSet::new(),
        };
        for due in share.due {
            if cancelled() {
                remember(&tally, "Stopped at your request.");
                return tally;
            }
            if client == Client::Agy
                && open.contains(&due.store.join(format!("{}.db", due.found.id)))
            {
                continue;
            }
            match move_one(&settings, &due) {
                Ok(true) => {
                    tally.moved += 1;
                    tally.freed += due.bytes;
                    report(&format!(
                        "{}: moved {} to the archive",
                        client.label(),
                        title(&due.found)
                    ));
                }
                Ok(false) => {}
                Err(why) => tally.trouble.push(format!(
                    "{}: {} could not move: {why}",
                    client.label(),
                    title(&due.found)
                )),
            }
        }
    }
    remember(&tally, "");
    tally
}

fn remember(tally: &Tally, note: &str) {
    let mut last = mcp::lock(&LAST, "the last archive run");
    *last = Last {
        at: index::now(),
        tally: tally.clone(),
        note: note.to_owned(),
    };
}

fn title(found: &Found) -> String {
    match found.title.trim() {
        "" => found.id.clone(),
        title => title.chars().take(60).collect(),
    }
}

/// Move one conversation. `Ok(false)` when it changed while it was copied and stays local.
fn move_one(settings: &Settings, due: &Due) -> Result<bool, String> {
    let client = due.client;
    let unit = unit(client, &due.store, &due.found)?;
    let outcome = (|| {
        // The marker comes first, so anything written after it shows as a change below, also
        // when it was written while OpenCode's rows were being copied out.
        let before = stamp(client, &due.store, &unit)?;
        if client == Client::Opencode {
            std::fs::create_dir_all(&unit.root)
                .map_err(|e| format!("cannot make {}: {e}", unit.root.display()))?;
            opencode::export(&due.store, &unit.ids, &unit.root.join(&unit.files[0]))?;
        }
        let folder = folder(settings, client);
        copy_checked(&unit.root, &folder, &unit.files)?;
        index::mark_archived(client.name(), &unit.ids, &unit.files.join("\n"))?;
        if stamp(client, &due.store, &unit)? != before {
            index::unmark_archived(client.name(), &unit.ids)?;
            return Ok(false);
        }
        remove(client, &unit)?;
        let keys: Vec<(String, String)> = unit
            .ids
            .iter()
            .map(|id| (client.name().to_owned(), id.clone()))
            .collect();
        index::set_gone(&keys, index::now())?;
        Ok(true)
    })();
    if client == Client::Opencode {
        // The small database was only the thing to copy; the archive holds it now, or it failed.
        let _ = std::fs::remove_file(unit.root.join(&unit.files[0]));
    }
    outcome
}

/// The client's folder in the archive.
fn folder(settings: &Settings, client: Client) -> String {
    format!(
        "{}/{}",
        settings.destination.trim_end_matches('/'),
        client.name()
    )
}

/// Copy the listed files from `from` to `to`, then check every one of them by hash.
fn copy_checked(from: &Path, to: &str, files: &[String]) -> Result<(), String> {
    let list = list_file(files)?;
    let from = from.to_string_lossy().into_owned();
    let listed = list.path().to_string_lossy().into_owned();
    rclone(&[
        "copy",
        &from,
        to,
        "--files-from-raw",
        &listed,
        "--no-traverse",
    ])?;
    rclone(&["check", &from, to, "--one-way", "--files-from-raw", &listed])
        .map_err(|why| format!("the copy does not match: {why}"))?;
    Ok(())
}

/// The file names rclone reads with `--files-from-raw`, one per line, in a file that goes when the
/// value does.
struct ListFile(PathBuf);

impl ListFile {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ListFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn list_file(files: &[String]) -> Result<ListFile, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = mcp::xdg::cache("history")?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let path = dir.join(format!(
        "files-{}-{}.txt",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut text = files.join("\n");
    text.push('\n');
    std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(ListFile(path))
}

// ---- reading the archive back ----------------------------------------------------------------------

/// Read into the index the archived conversations that it does not have.
///
/// The index keeps archived conversations, but the archive holds their files too. So an index that was
/// lost, or one on a new machine, gets them back here. It lists the destination, takes the files that
/// no archived row names, downloads them into the cache directory, and reads them with the client's
/// own reader. When the destination cannot be reached, the archived rows the index has stay as they
/// are.
fn recover(
    settings: &Settings,
    report: &mut dyn FnMut(&str),
    cancelled: &dyn Fn() -> bool,
    tally: &mut Tally,
) {
    let Ok(clients) = settings::all() else {
        return;
    };
    for (client, setting) in clients {
        if cancelled() {
            return;
        }
        let folder = folder(settings, client);
        let listed = match rclone(&["lsf", "-R", "--files-only", &folder]) {
            Ok(text) => text,
            // A client with nothing archived yet has no folder, and that is not a fault.
            Err(why) if why.contains("directory not found") => continue,
            Err(why) => {
                tally.trouble.push(format!(
                    "{}: the archive cannot be listed: {why}",
                    client.label()
                ));
                continue;
            }
        };
        let known = match index::archived_files(client.name()) {
            Ok(known) => known,
            Err(why) => {
                tally.trouble.push(why);
                continue;
            }
        };
        let missing: Vec<String> = listed
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !known.contains(*line))
            .map(str::to_owned)
            .collect();
        if missing.is_empty() {
            continue;
        }
        let local: HashSet<String> = match setting.path.trim() {
            "" => HashSet::new(),
            path => client
                .sessions(Path::new(path))
                .map(|found| found.into_iter().map(|f| f.id).collect())
                .unwrap_or_default(),
        };
        match read_back(settings, client, &missing, &local) {
            Ok(count) => {
                if count > 0 {
                    report(&format!(
                        "{}: {count} archived conversations read back into the index",
                        client.label()
                    ));
                }
                tally.recovered += count;
            }
            Err(why) => tally.trouble.push(format!(
                "{}: the archive cannot be read back: {why}",
                client.label()
            )),
        }
    }
}

/// Download `missing` from the client's folder and index each conversation in it as archived.
fn read_back(
    settings: &Settings,
    client: Client,
    missing: &[String],
    local: &HashSet<String>,
) -> Result<usize, String> {
    let incoming = mcp::xdg::cache("history")?
        .join("incoming")
        .join(client.name());
    let _ = std::fs::remove_dir_all(&incoming);
    std::fs::create_dir_all(&incoming)
        .map_err(|e| format!("cannot make {}: {e}", incoming.display()))?;
    let outcome = (|| {
        let list = list_file(missing)?;
        rclone(&[
            "copy",
            &folder(settings, client),
            &incoming.to_string_lossy(),
            "--files-from-raw",
            &list.path().to_string_lossy(),
            "--no-traverse",
        ])?;
        // The stores the reader reads: one directory, or for OpenCode one database per root.
        let stores: Vec<PathBuf> = match client {
            Client::Claude | Client::Codex => vec![incoming.clone()],
            Client::Agy => vec![incoming.join("conversations")],
            Client::Opencode => missing
                .iter()
                .filter(|file| file.ends_with(".db"))
                .map(|file| incoming.join(file))
                .collect(),
        };
        let mut count = 0;
        for store in stores {
            let found = client.sessions(&store)?;
            for session in found {
                if local.contains(&session.id) {
                    continue;
                }
                let files = match client {
                    Client::Opencode => vec![
                        store
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    ],
                    _ => relative(&incoming, &files(client, &store, &incoming, &session)?)?,
                };
                let read = client.messages(&store, &session)?;
                index::put(client, &session, &read)?;
                index::mark_archived(
                    client.name(),
                    std::slice::from_ref(&session.id),
                    &files.join("\n"),
                )?;
                count += 1;
            }
        }
        Ok(count)
    })();
    let _ = std::fs::remove_dir_all(&incoming);
    outcome
}

// ---- restoring -------------------------------------------------------------------------------------

/// Copy one archived conversation back into its client's local store, so the client can resume it.
///
/// The archive keeps its copy, and the local copy wins while it is there.
pub fn restore(client: Client, id: &str) -> Result<String, String> {
    if client == Client::Opencode {
        return Err(
            "OpenCode has no command that imports a conversation, so an archived OpenCode \
             conversation can be searched and read, but not restored"
                .to_owned(),
        );
    }
    let settings = settings()?;
    if settings.destination.is_empty() {
        return Err("the archive has no destination".to_owned());
    }
    let files = index::archived_of(client.name(), id)?
        .ok_or_else(|| format!("{} has no archived conversation {id}", client.label()))?;
    let setting = settings::get(client)?;
    if setting.path.trim().is_empty() {
        return Err(format!(
            "{} has no path set, so there is nowhere to restore to",
            client.label()
        ));
    }
    let store = PathBuf::from(&setting.path);
    let root = root(client, &store)?;
    if let Some(there) = files.iter().find(|file| root.join(file).exists()) {
        return Err(format!(
            "{} is already on this machine, so the conversation is local and there is nothing to \
             restore",
            root.join(there).display()
        ));
    }
    std::fs::create_dir_all(&root).map_err(|e| format!("cannot make {}: {e}", root.display()))?;
    let list = list_file(&files)?;
    let folder = folder(&settings, client);
    let root_text = root.to_string_lossy().into_owned();
    let listed = list.path().to_string_lossy().into_owned();
    rclone(&[
        "copy",
        &folder,
        &root_text,
        "--files-from-raw",
        &listed,
        "--no-traverse",
    ])?;
    rclone(&[
        "check",
        &folder,
        &root_text,
        "--one-way",
        "--files-from-raw",
        &listed,
    ])
    .map_err(|why| format!("the restored copy does not match: {why}"))?;
    index::mark_restored(client.name(), id)?;
    index::set_gone(&[(client.name().to_owned(), id.to_owned())], 0)?;
    Ok(format!(
        "Restored {} file{} into {}. Resume it with: {}",
        files.len(),
        if files.len() == 1 { "" } else { "s" },
        root.display(),
        client.resume().replace("{id}", id)
    ))
}

// ---- the status card -------------------------------------------------------------------------------

/// The settings and the last run, for the page. Cheap: a file read and a lock.
pub fn card() -> Value {
    let mut out = match settings() {
        Ok(settings) => json!({
            "on": settings.on,
            "destination": settings.destination,
            "older_than_days": settings.older_than_days,
            "most_per_client": settings.most_per_client,
        }),
        Err(why) => json!({ "problem": why }),
    };
    let last = mcp::lock(&LAST, "the last archive run").clone();
    if last.at > 0 {
        out["last"] = json!({
            "at": net::tz::format(net::Stamp::from_unix(last.at)),
            "moved": last.tally.moved,
            "freed": index::readable(last.tally.freed),
            "recovered": last.tally.recovered,
            "note": last.note,
        });
        if !last.tally.trouble.is_empty() {
            out["last"]["trouble"] = json!(last.tally.trouble);
        }
    }
    out
}

/// The plan as the page shows it.
pub fn plan_card() -> Result<Value, String> {
    let settings = settings()?;
    let mut clients = Vec::new();
    for (client, share) in plan(&settings)? {
        clients.push(match share {
            Ok(share) => {
                let freed: u64 = share.due.iter().map(|due| due.bytes).sum();
                json!({
                    "client": client.name(),
                    "label": client.label(),
                    "held": index::readable(share.held),
                    "due": share.due.len(),
                    "frees": index::readable(freed),
                    "waiting": share.waiting,
                    "oldest": share.due.iter().take(5).map(|due| json!({
                        "session": due.found.id,
                        "title": title(&due.found),
                        "updated": net::tz::format(net::Stamp::from_unix(due.updated)),
                        "size": index::readable(due.bytes),
                        "rule": due.why,
                    })).collect::<Vec<_>>(),
                })
            }
            Err(why) => json!({ "client": client.name(), "label": client.label(), "problem": why }),
        });
    }
    Ok(json!({ "on": settings.on, "clients": clients }))
}

// ---- running programs ------------------------------------------------------------------------------

/// Run rclone with these arguments and answer with what it printed.
fn rclone(args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("rclone");
    command.args(args);
    bounded(command, RCLONE_LIMIT)
}

/// Run a program with nothing on its input, stop it when it takes longer than `limit`, and answer
/// with its output, or with what it said on stderr when it failed.
fn bounded(mut command: Command, limit: Duration) -> Result<String, String> {
    let name = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {name}: {e}"))?;
    // Read both pipes on threads of their own, so a program that prints a lot never blocks on a
    // full pipe while this waits for it.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_string(&mut text);
            }
            text
        })
    };
    let out = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{name} took longer than {} seconds and was stopped",
                    limit.as_secs()
                ));
            }
            Err(e) => return Err(format!("cannot wait for {name}: {e}")),
        }
    };
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    if status.success() {
        Ok(out)
    } else {
        let said = err.trim();
        Err(match said.lines().last() {
            Some(line) => format!("{name} failed: {}", line.trim()),
            None => format!("{name} failed with {status}"),
        })
    }
}
