//! Integration tests for the caption backend, each driving the real binary over a real socket.
//!
//! No test here reaches a provider: what is tested first is everything up to the moment money
//! would be spent - the doors, the status card, the kinds, the providers and slots. The tests that
//! drive the model path against a fake provider arrive with the dialect step of the build.
//!
//! The daemon keeps its settings under `$XDG_CONFIG_HOME` and its table under `$XDG_DATA_HOME`, so
//! this binary points both at a directory of its own before starting anything; without the second,
//! a test run would write into the developer's real `~/.local/share`.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, Once};

use mcp::testing::{Conn, Daemon};
use mcp::{Value, json};

#[path = "fake.rs"]
mod fake;
use fake::Fake;

/// A daemon, and the lock that makes this test the only one running.
///
/// Every daemon here reads the same settings file and the same table, because the XDG directories
/// are per process, not per test. Holding one lock for the whole of each test makes them run one
/// at a time, and each fresh daemon starts from a wiped slate, so the order does not matter.
struct Alone {
    daemon: Daemon,
    _held: MutexGuard<'static, ()>,
}

impl std::ops::Deref for Alone {
    type Target = Daemon;

    fn deref(&self) -> &Daemon {
        &self.daemon
    }
}

fn scratch() -> PathBuf {
    std::env::temp_dir().join(format!("mcp-mediacaption-tests-{}", std::process::id()))
}

/// Where the daemon's settings land.
fn config_dir() -> PathBuf {
    scratch().join("config").join("mcp-mediacaption")
}

/// Where the daemon's table and parts land.
fn data_dir() -> PathBuf {
    scratch().join("data").join("mcp-mediacaption")
}

fn daemon() -> Alone {
    daemon_with(&[], false)
}

/// Spawn a daemon with extra environment variables, and with the settings and data of the
/// previous daemon kept when `keep` is set, for the tests about restarts.
fn daemon_with(vars: &[(&str, &str)], keep: bool) -> Alone {
    spawn(vars, keep, || {})
}

/// Spawn a daemon over a table that `write` makes first, for the tests about a file an earlier
/// daemon left. `write` runs with the directories wiped and the lock held.
fn daemon_over(write: impl FnOnce()) -> Alone {
    spawn(&[], false, write)
}

fn spawn(vars: &[(&str, &str)], keep: bool, before: impl FnOnce()) -> Alone {
    static PREPARED: Once = Once::new();
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    let held = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    PREPARED.call_once(|| {
        let root = scratch();
        let _ = std::fs::remove_dir_all(&root);
        // SAFETY: the lock above means no other thread of this binary is running a test, so none
        // is spawning a process or reading the environment. `Once` means this runs exactly once.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", root.join("config")) };
        unsafe { std::env::set_var("XDG_DATA_HOME", root.join("data")) };
    });
    if !keep {
        // A wiped slate per test: the lock is held, so nothing else is using these directories.
        let _ = std::fs::remove_dir_all(config_dir());
        let _ = std::fs::remove_dir_all(data_dir());
    }
    before();
    // SAFETY: as above - the lock is held, and the variables are read once, at the spawn.
    for (name, value) in vars {
        unsafe { std::env::set_var(name, value) };
    }
    let daemon = Daemon::start(env!("CARGO_BIN_EXE_mediacaptiond"), "mediacaption");
    for (name, _) in vars {
        unsafe { std::env::remove_var(name) };
    }
    Alone {
        daemon,
        _held: held,
    }
}

fn tool_names(conn: &mut Conn) -> Vec<String> {
    let mut names: Vec<String> = conn
        .list_all("tools/list", "tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect();
    names.sort();
    names
}

/// The kind's record on the status card.
fn kind_on_card(card: &mcp::Value, kind: &str) -> mcp::Value {
    card["kinds"]
        .as_array()
        .expect("kinds on the card")
        .iter()
        .find(|entry| entry["kind"] == kind)
        .unwrap_or_else(|| panic!("no `{kind}` on the card: {card}"))
        .clone()
}

/// Test 1: `cargo xtask install` writes every unit from this list, so it is the one place a door
/// is named.
#[test]
fn the_daemon_reports_the_doors_it_declares_and_serves_none() {
    let dir = std::env::temp_dir().join(format!("mcp-mediacaption-doors-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp runtime dir");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_mediacaptiond"))
        .env("XDG_RUNTIME_DIR", &dir)
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_PID")
        .arg("--doors")
        .output()
        .expect("the daemon runs");
    assert!(out.status.success(), "{out:?}");
    assert!(
        !dir.join("mcp-mediacaption.sock").exists(),
        "--doors bound a socket instead of only reporting"
    );
    let _ = std::fs::remove_dir_all(&dir);

    let said = String::from_utf8_lossy(&out.stdout);
    let doors: Vec<Vec<&str>> = said
        .lines()
        .map(|line| line.split('\t').collect())
        .collect();
    assert_eq!(doors.len(), 2, "mediacaption declares two doors: {said}");
    assert_eq!(doors[0][0..2], ["main", "mcp-mediacaption"], "{said}");
    assert_eq!(
        doors[1][0..2],
        ["admin", "mcp-mediacaption-admin"],
        "{said}"
    );
}

/// Test 2: the bare door is the work and the admin door is the configuration, and no tool is on
/// both, because a door that held the other's tools would be a superset.
#[test]
fn the_two_doors_share_no_tool() {
    let daemon = daemon();

    let mut agent = daemon.connect();
    agent.open();
    let main = tool_names(&mut agent);
    assert_eq!(
        main,
        [
            "batch",
            "caption",
            "discard",
            "inspect",
            "list_kinds",
            "lookup"
        ],
        "the bare door serves exactly the six"
    );

    let mut admin = daemon.door("admin");
    admin.open();
    let admin_names = tool_names(&mut admin);
    assert_eq!(
        admin_names,
        [
            "add_provider",
            "collect",
            "forget",
            "list_work",
            "remove_provider",
            "reset_kind",
            "set_journal",
            "test_provider",
            "update_kind",
            "update_provider",
            "update_slot",
        ],
        "the admin door serves exactly the eleven"
    );
    for name in &main {
        assert!(!admin_names.contains(name), "`{name}` is on both doors");
    }
}

/// Test 3, the half with no network in it: the status card answers on a fresh install, before
/// anybody has done anything, and reports whether ffmpeg is here. The half with a hung provider
/// arrives with the dialect step.
#[test]
fn the_status_card_answers_on_a_fresh_install() {
    let daemon = daemon();
    let mut conn = daemon.connect();
    conn.open();

    let card = conn.resource("mcp://status");
    // A fresh install is already set up, bar the keys: three providers with their URLs and models,
    // and both slots pointed at a pair that works. The only thing missing is a key.
    let seeded: Vec<&str> = card["providers"]
        .as_array()
        .expect("providers")
        .iter()
        .map(|p| p["provider"].as_str().expect("a name"))
        .collect();
    assert_eq!(seeded, ["OpenRouter", "OpenAI", "Gemini"], "{card}");
    let gemini = &card["providers"][2];
    assert_eq!(
        gemini["url"], "https://generativelanguage.googleapis.com/v1beta",
        "{card}"
    );
    assert_eq!(
        gemini["synchronous_models"],
        json!(["gemini-3.7-flash"]),
        "{card}"
    );
    assert_eq!(
        gemini["batch_models"],
        json!(["gemini-3.7-flash"]),
        "{card}"
    );
    // OpenRouter has no batch API, so its batch list is empty and the batch slot cannot name it.
    assert_eq!(card["providers"][0]["batch_models"], json!([]), "{card}");
    // `key` is left alone here: the keyring is this machine's, not the test's, so a developer with
    // a key already filed under one of these names would fail an assertion about a key nobody in
    // this test put anywhere.
    assert_eq!(
        card["slots"],
        json!([
            { "slot": "synchronous", "provider": "OpenRouter", "model": "xiaomi/mimo-v2.5" },
            { "slot": "batch", "provider": "Gemini", "model": "gemini-3.7-flash" },
        ]),
        "{card}"
    );
    assert_eq!(card["items"]["done"], 0, "{card}");
    assert_eq!(card["open_batches"], 0, "{card}");
    assert_eq!(card["journal"], "info", "{card}");
    // The suite needs ffmpeg from the preparation step on, so the card must say it is here.
    assert_eq!(card["ffmpeg"], true, "{card}");
    assert!(card.get("problem").is_none(), "{card}");
}

/// Test 4: the kinds, their defaults, their ranges, and the two ways a bad value is met: refused
/// by name from a tool, carried as a `problem` from a hand-edited file.
#[test]
fn a_kind_is_edited_within_its_ranges_and_reset() {
    {
        let daemon = daemon();
        let mut agent = daemon.connect();
        agent.open();
        let mut admin = daemon.door("admin");
        admin.open();

        // The five, with their defaults and the tables a setting must come from.
        let listed = agent.tool("list_kinds", json!({}));
        assert_eq!(listed["result"]["isError"], false, "{listed}");
        let kinds = &listed["result"]["structuredContent"]["kinds"];
        assert_eq!(kinds.as_array().expect("a list").len(), 5, "{listed}");
        let image = kinds
            .as_array()
            .expect("a list")
            .iter()
            .find(|k| k["kind"] == "image")
            .expect("image");
        assert_eq!(image["long_edge"], 512, "{listed}");
        assert_eq!(image["quality"], 80, "{listed}");
        assert!(
            image["prompt"]
                .as_str()
                .expect("a prompt")
                .contains("search index")
        );
        let tables = &listed["result"]["structuredContent"];
        assert!(
            tables["sample_rates"]
                .as_array()
                .expect("rates")
                .contains(&json!(44100))
        );
        assert!(
            tables["bitrates_above_24000"]
                .as_array()
                .expect("rates")
                .contains(&json!(320))
        );

        // A change within range lands, and the card marks the field as changed.
        let changed = admin.tool("update_kind", json!({ "kind": "image", "long_edge": 1280 }));
        assert_eq!(changed["result"]["isError"], false, "{changed}");
        let card = admin.resource("mcp://status");
        let image = kind_on_card(&card, "image");
        assert_eq!(image["long_edge"], 1280, "{card}");
        assert_eq!(image["changed"], json!(["long_edge"]), "{card}");

        // A field the kind does not have, and values off the ranges and tables, are refused by name.
        let refused = admin.text("update_kind", json!({ "kind": "image", "frames": 3 }));
        assert!(refused.contains("frames"), "{refused}");
        let refused = admin.text("update_kind", json!({ "kind": "image", "long_edge": 10 }));
        assert!(
            refused.contains("64") && refused.contains("8000"),
            "{refused}"
        );
        let refused = admin.text(
            "update_kind",
            json!({ "kind": "speech", "sample_rate": 20000 }),
        );
        assert!(
            refused.contains("20000") && refused.contains("22050"),
            "{refused}"
        );

        // Reset brings the shipped default back.
        let reset = admin.tool("reset_kind", json!({ "kind": "image" }));
        assert_eq!(reset["result"]["isError"], false, "{reset}");
        let card = admin.resource("mcp://status");
        let image = kind_on_card(&card, "image");
        assert_eq!(image["long_edge"], 512, "{card}");
        assert_eq!(image["changed"], json!([]), "{card}");

        // An unknown kind is refused naming the five, wherever it arrives.
        let refused = agent.text("caption", json!({ "kind": "movie", "sha256": "00" }));
        assert!(refused.contains("the kinds are"), "{refused}");
    }

    // A hand-edited file with a value out of range is a problem on the card, not a dead daemon,
    // and the tool meant to repair the setting still answers.
    let daemon = daemon();
    std::fs::create_dir_all(config_dir()).expect("the config dir");
    std::fs::write(
        config_dir().join("settings.json"),
        r#"{ "kinds": { "image": { "quality": 101 } } }"#,
    )
    .expect("a poisoned settings file");
    let mut admin = daemon.door("admin");
    admin.open();
    let card = admin.resource("mcp://status");
    assert!(
        card["problem"]
            .as_str()
            .is_some_and(|p| p.contains("quality")),
        "{card}"
    );
    assert_eq!(
        kind_on_card(&card, "image")["quality"],
        80,
        "the default stands: {card}"
    );
    let repaired = admin.tool("update_kind", json!({ "kind": "image", "quality": 90 }));
    assert_eq!(repaired["result"]["isError"], false, "{repaired}");
    let card = admin.resource("mcp://status");
    assert!(card.get("problem").is_none(), "{card}");
    assert_eq!(kind_on_card(&card, "image")["quality"], 90, "{card}");
}

/// A settings file an older daemon left, spelling the slot `immediate`, is read under the new
/// spelling: the card shows the slot and the list, and the first change writes the file back with
/// no `immediate` left in it.
#[test]
fn a_file_from_before_the_rename_is_read_and_written_back() {
    let daemon = daemon_over(|| {
        std::fs::create_dir_all(config_dir()).expect("the config dir");
        std::fs::write(
            config_dir().join("settings.json"),
            r#"{
                "providers": [{ "provider": "Two", "dialect": "openai", "url": "http://127.0.0.1:9/v1",
                                "immediate_models": ["quick"], "batch_models": ["slow"] }],
                "slots": { "immediate": { "provider": "Two", "model": "quick" } }
            }"#,
        )
        .expect("the old file");
    });
    let mut admin = daemon.door("admin");
    admin.open();
    let card = admin.resource("mcp://status");
    assert_eq!(
        card["slots"][0],
        json!({ "slot": "synchronous", "provider": "Two", "model": "quick" }),
        "{card}"
    );
    let provider = card["providers"]
        .as_array()
        .and_then(|all| all.iter().find(|p| p["provider"] == "Two"))
        .expect("the provider on the card");
    assert_eq!(
        provider["synchronous_models"],
        json!(["quick"]),
        "{provider}"
    );

    // The first change a person makes writes the file back in the new spelling.
    let chosen = admin.tool("set_journal", json!({ "level": "debug" }));
    assert_eq!(chosen["result"]["isError"], false, "{chosen}");
    let file = std::fs::read_to_string(config_dir().join("settings.json")).expect("the file");
    assert!(file.contains("\"synchronous_models\""), "{file}");
    assert!(file.contains("\"synchronous\""), "{file}");
    assert!(!file.contains("immediate"), "{file}");
}

/// Test 5: providers and slots - added, chosen, changed underneath a slot, and removed, with the
/// open-batch refusal in the middle.
#[test]
fn a_provider_is_added_chosen_and_removed() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    let added = admin.tool(
        "add_provider",
        json!({
            "provider": "Fake", "dialect": "openai",
            "url": "http://127.0.0.1:9/v1",
            "synchronous_models": ["m1", "m2"], "batch_models": ["m1", "m2"],
        }),
    );
    assert_eq!(added["result"]["isError"], false, "{added}");

    // A name typed in another case reaches the same provider, and the card shows the slot.
    let chosen = admin.tool(
        "update_slot",
        json!({ "slot": "synchronous", "provider": "fake", "model": "m1" }),
    );
    assert_eq!(chosen["result"]["isError"], false, "{chosen}");
    let card = admin.resource("mcp://status");
    assert_eq!(
        card["slots"],
        json!([
            { "slot": "synchronous", "provider": "Fake", "model": "m1" },
            { "slot": "batch", "provider": "Gemini", "model": "gemini-3.7-flash" },
        ]),
        "{card}"
    );

    // A model the provider does not offer is refused.
    let refused = admin.text(
        "update_slot",
        json!({ "slot": "batch", "provider": "Fake", "model": "nope" }),
    );
    assert!(refused.contains("model list"), "{refused}");

    // Dropping the chosen model from the list empties the slot, and the reply says so.
    let narrowed = admin.tool(
        "update_provider",
        json!({ "provider": "FAKE", "synchronous_models": ["m2"], "batch_models": ["m2"] }),
    );
    assert_eq!(narrowed["result"]["isError"], false, "{narrowed}");
    let said = narrowed["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    assert!(said.contains("emptied the synchronous slot"), "{said}");
    let card = admin.resource("mcp://status");
    assert_eq!(
        card["slots"],
        json!([
            { "slot": "synchronous" },
            { "slot": "batch", "provider": "Gemini", "model": "gemini-3.7-flash" },
        ]),
        "{card}"
    );

    // With an open batch, removal is refused: the provider holds paid answers nobody could fetch
    // afterwards. The card is read first so the daemon has made its table.
    let table = data_dir().join("captions.sqlite");
    assert!(table.is_file(), "the daemon made its table: {card}");
    let sql = rusqlite::Connection::open(&table).expect("open the table");
    sql.execute(
        "INSERT INTO batch (id, provider, model, dialect, submitted, polled)
         VALUES ('batches/x1', 'Fake', 'm2', 'openai', '2026-08-24T00:00:00Z', '2026-08-24T00:00:00Z')",
        (),
    )
    .expect("an open batch");
    let refused = admin.text("remove_provider", json!({ "provider": "fake" }));
    assert!(refused.contains("collect"), "{refused}");

    // Once the batch is closed, removal goes through, and any slot naming the provider empties.
    sql.execute("UPDATE batch SET closed = '2026-08-24T01:00:00Z'", ())
        .expect("close the batch");
    let chosen = admin.tool(
        "update_slot",
        json!({ "slot": "batch", "provider": "Fake", "model": "m2" }),
    );
    assert_eq!(chosen["result"]["isError"], false, "{chosen}");
    let removed = admin.tool("remove_provider", json!({ "provider": "fake" }));
    assert_eq!(removed["result"]["isError"], false, "{removed}");
    let card = admin.resource("mcp://status");
    // Only the added one goes; the seeded providers are not this call's business.
    let left: Vec<&str> = card["providers"]
        .as_array()
        .expect("providers")
        .iter()
        .map(|p| p["provider"].as_str().expect("a name"))
        .collect();
    assert_eq!(left, ["OpenRouter", "OpenAI", "Gemini"], "{card}");
    assert_eq!(
        card["slots"],
        json!([{ "slot": "synchronous" }, { "slot": "batch" }]),
        "{card}"
    );
}

/// A provider serves `caption` and `batch` from different endpoints, so it keeps a list for each
/// and a slot may only name a model from its own. A provider with no batch API has no batch
/// models, and the `batch` slot cannot be pointed at it at all.
#[test]
fn each_slot_takes_a_model_from_its_own_list() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    let added = admin.tool(
        "add_provider",
        json!({
            "provider": "Two", "dialect": "openai", "url": "http://127.0.0.1:9/v1",
            "synchronous_models": ["quick"], "batch_models": ["slow"],
        }),
    );
    assert_eq!(added["result"]["isError"], false, "{added}");

    // Each slot refuses the other's model by name, and takes its own.
    let refused = admin.text(
        "update_slot",
        json!({ "slot": "batch", "provider": "Two", "model": "quick" }),
    );
    assert!(refused.contains("batch model list"), "{refused}");
    let refused = admin.text(
        "update_slot",
        json!({ "slot": "synchronous", "provider": "Two", "model": "slow" }),
    );
    assert!(refused.contains("synchronous model list"), "{refused}");
    for (slot, model) in [("synchronous", "quick"), ("batch", "slow")] {
        let chosen = admin.tool(
            "update_slot",
            json!({ "slot": slot, "provider": "Two", "model": model }),
        );
        assert_eq!(chosen["result"]["isError"], false, "{chosen}");
    }

    // Dropping a model from one list empties that slot and leaves the other alone.
    let narrowed = admin.tool(
        "update_provider",
        json!({ "provider": "Two", "batch_models": [] }),
    );
    let said = narrowed["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    assert!(said.contains("emptied the batch slot"), "{said}");
    let card = admin.resource("mcp://status");
    assert_eq!(
        card["slots"],
        json!([
            { "slot": "synchronous", "provider": "Two", "model": "quick" },
            { "slot": "batch" },
        ]),
        "{card}"
    );

    // With no batch models left, the batch slot cannot be pointed at it at all.
    let refused = admin.text(
        "update_slot",
        json!({ "slot": "batch", "provider": "Two", "model": "slow" }),
    );
    assert!(refused.contains("no batch models"), "{refused}");
}

/// Two admin calls at once, on their own connections, each changing a different setting: both
/// must survive. Every admin tool reads the settings, changes its own part, and writes the whole
/// file back, so one that read before the other wrote used to overwrite it - seen live when an
/// `add_provider` outlived an `update_slot` and put the slot back to unset.
#[test]
fn two_admin_calls_at_once_do_not_overwrite_each_other() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    admin.tool(
        "add_provider",
        json!({
            "provider": "First", "dialect": "openai",
            "url": "http://127.0.0.1:9/v1", "synchronous_models": ["m1"],
        }),
    );

    // One call points a slot, the other adds a second provider. Neither touches what the other
    // changes, so a run that loses either one lost it to the write, not to the tools disagreeing.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut conn = daemon.door("admin");
            conn.open();
            conn.tool(
                "update_slot",
                json!({ "slot": "synchronous", "provider": "First", "model": "m1" }),
            );
        });
        scope.spawn(|| {
            let mut conn = daemon.door("admin");
            conn.open();
            conn.tool(
                "add_provider",
                json!({
                    "provider": "Second", "dialect": "openai",
                    "url": "http://127.0.0.1:9/v2", "synchronous_models": ["m2"],
                }),
            );
        });
    });

    let card = admin.resource("mcp://status");
    let names: Vec<&str> = card["providers"]
        .as_array()
        .expect("providers")
        .iter()
        .filter_map(|p| p["provider"].as_str())
        .collect();
    assert!(
        names.contains(&"First") && names.contains(&"Second"),
        "{card}"
    );
    assert_eq!(
        card["slots"][0],
        json!({ "slot": "synchronous", "provider": "First", "model": "m1" }),
        "the slot was overwritten by the other call: {card}"
    );
}

// ---- what the provider tests share -----------------------------------------------------------------

/// Generate a piece of media with ffmpeg into `dir`. The suite needs ffmpeg anyway, and a failure
/// here names the package.
fn media(dir: &std::path::Path, name: &str, args: &[&str]) -> PathBuf {
    std::fs::create_dir_all(dir).expect("a media dir");
    let out = dir.join(name);
    let mut all = vec!["-nostdin", "-hide_banner", "-loglevel", "error", "-y"];
    all.extend_from_slice(args);
    all.push(out.to_str().expect("UTF-8"));
    let ran = std::process::Command::new("ffmpeg")
        .args(&all)
        .output()
        .expect("ffmpeg runs; install the ffmpeg package");
    assert!(
        ran.status.success(),
        "ffmpeg could not make {name}: {}",
        String::from_utf8_lossy(&ran.stderr)
    );
    out
}

/// The hash the daemon must answer with, computed the same way `sha256sum` does.
fn sha_of(path: &std::path::Path) -> String {
    let file = std::fs::File::open(path).expect("the file");
    net::hash::sha256(std::io::BufReader::new(file), || false).expect("a hash")
}

/// A connection straight into the daemon's table, for the tests that move time: where a test
/// needs hours to have passed, it writes the table rather than sleeping.
fn table() -> rusqlite::Connection {
    let sql = rusqlite::Connection::open(data_dir().join("captions.sqlite")).expect("the table");
    sql.busy_timeout(std::time::Duration::from_millis(5000))
        .expect("a busy timeout");
    sql
}

/// The counters of one image row: hits, asks, failures.
fn counters(sha256: &str) -> (i64, i64, i64) {
    table()
        .query_row(
            "SELECT hits, asks, failures FROM item WHERE kind = 'image' AND sha256 = ?1",
            (sha256,),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the row")
}

fn hours_ago(hours: i64) -> String {
    net::Stamp::from_unix(net::Stamp::now().unix() - hours * 3600).iso()
}

/// Add the fake as the provider `Fake` with the model `m1` and point `slots` at it.
fn wire_up(daemon: &Daemon, fake: &Fake, dialect: &str, slots: &[&str]) -> Conn {
    let mut admin = daemon.door("admin");
    admin.open();
    let added = admin.tool(
        "add_provider",
        json!({
            "provider": "Fake", "dialect": dialect, "url": fake.url,
            "synchronous_models": ["m1"], "batch_models": ["m1"],
        }),
    );
    assert_eq!(added["result"]["isError"], false, "{added}");
    for slot in slots {
        let chosen = admin.tool(
            "update_slot",
            json!({ "slot": slot, "provider": "Fake", "model": "m1" }),
        );
        assert_eq!(chosen["result"]["isError"], false, "{chosen}");
    }
    admin
}

/// Wait for work that runs behind an answer until `ready` says it landed. The budget is fifteen
/// seconds, because a poll that meets a 503 retries with waits of 2 s and 8 s before it records
/// the problem, and that is the rule under test, not a delay to shorten.
fn settle(mut ready: impl FnMut() -> bool) {
    for _ in 0..300 {
        if ready() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// A chat completion the way the OpenAI dialect answers, `null` fields included, because a real
/// provider sends them and the daemon must not store them.
fn openai_answer(caption: &str, finish: &str) -> Value {
    json!({
        "id": "chatcmpl-1", "object": "chat.completion", "model": "fake-openai-9",
        "system_fingerprint": null,
        "choices": [{
            "index": 0, "finish_reason": finish,
            "message": { "role": "assistant", "content": caption, "refusal": null },
        }],
        "usage": { "prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30 },
    })
}

/// A GenerateContentResponse the way the gemini dialect answers.
fn gemini_answer(caption: &str) -> Value {
    json!({
        "candidates": [{
            "content": { "parts": [{ "text": caption }], "role": "model" },
            "finishReason": "STOP",
        }],
        "modelVersion": "fake-gemini-7",
        "usageMetadata": { "promptTokenCount": 5, "candidatesTokenCount": 9 },
    })
}

/// A gemini batch operation as the listing shows it.
fn op(name: &str, done: bool) -> Value {
    json!({
        "name": name, "done": done,
        "metadata": { "state": if done { "BATCH_STATE_SUCCEEDED" } else { "BATCH_STATE_RUNNING" } },
    })
}

fn listing(ops: Vec<Value>) -> Value {
    json!({ "operations": ops })
}

/// A finished gemini operation carrying its inlined responses, in the REST reference's nesting.
fn op_results(name: &str, entries: Vec<Value>) -> Value {
    json!({
        "name": name, "done": true,
        "metadata": { "state": "BATCH_STATE_SUCCEEDED" },
        "response": { "inlinedResponses": { "inlinedResponses": entries } },
    })
}

fn entry_ok(key: &str, caption: &str) -> Value {
    json!({ "metadata": { "key": key }, "response": gemini_answer(caption) })
}

/// Test 6: `caption` against the openai dialect, hits and refusals included.
#[test]
fn caption_asks_the_openai_dialect_once_and_remembers() {
    let daemon = daemon();
    let fake = Fake::start();
    fake.on(
        "POST",
        "/chat/completions",
        200,
        &openai_answer("A red square.", "stop"),
    );
    let _admin = wire_up(&daemon, &fake, "openai", &["synchronous"]);
    let mut agent = daemon.connect();
    agent.open();
    let mdir = scratch().join("media-t6");
    let red = media(
        &mdir,
        "red.png",
        &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
    );
    let sha = sha_of(&red);

    // The first call pays: prepared, asked, done, and the parts are gone the moment it lands.
    let first = agent.tool(
        "caption",
        json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
    );
    assert_eq!(first["result"]["isError"], false, "{first}");
    let item = &first["result"]["structuredContent"];
    assert_eq!(item["state"], "done", "{first}");
    assert_eq!(item["caption"], "A red square.", "{first}");
    assert_eq!(item["model"], "Fake/m1", "{first}");
    assert_eq!(item["sha256"], json!(sha), "{first}");
    assert_eq!(item["path"], json!(red.to_str().expect("UTF-8")), "{first}");
    assert_eq!(item["needs_original"], false, "{first}");
    assert!(
        !data_dir()
            .join("parts")
            .join(format!("{sha}-image"))
            .exists()
    );
    assert_eq!(
        counters(&sha),
        (0, 1, 0),
        "asked once, never served from the table"
    );

    // The request carried the picture as a data URL, the prompt last, and the token cap.
    let asks = fake.requests("/chat/completions");
    assert_eq!(asks.len(), 1, "one paid request");
    let body: Value = mcp::serde_json::from_str(&asks[0].body).expect("JSON");
    let content = body["messages"][0]["content"]
        .as_array()
        .expect("content")
        .clone();
    assert_eq!(content[0]["type"], "image_url", "{body}");
    assert!(
        content[0]["image_url"]["url"]
            .as_str()
            .expect("a url")
            .starts_with("data:image/jpeg;base64,"),
        "{body}"
    );
    assert_eq!(content.last().expect("a prompt")["type"], "text", "{body}");
    assert!(
        content.last().expect("a prompt")["text"]
            .as_str()
            .expect("text")
            .contains("search index")
    );
    assert_eq!(body["max_completion_tokens"], 16000, "{body}");

    // A second call is a hit: the fake is not reached again, and `lookup` says the same.
    let again = agent.tool(
        "caption",
        json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
    );
    assert_eq!(
        again["result"]["structuredContent"]["state"], "done",
        "{again}"
    );
    assert_eq!(fake.count("/chat/completions"), 1, "a hit costs nothing");
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "image", "sha256": sha }] }),
    );
    assert_eq!(
        looked["result"]["structuredContent"]["items"][0]["caption"], "A red square.",
        "{looked}"
    );
    // Both were hits. `inspect` reports the counters and is not one itself.
    assert_eq!(
        counters(&sha),
        (2, 1, 0),
        "the second caption and the lookup were hits"
    );
    let inspected = agent.tool(
        "inspect",
        json!({ "items": [{ "kind": "image", "sha256": sha }] }),
    );
    let record = &inspected["result"]["structuredContent"]["items"][0];
    assert_eq!(
        (&record["hits"], &record["asks"], &record["failures"]),
        (&json!(2), &json!(1), &json!(0)),
        "{record}"
    );
    assert_eq!(counters(&sha), (2, 1, 0), "inspect is not a hit");

    // A wrong hash with a path is refused naming both; an unknown hash alone is missing.
    let wrong = "0".repeat(64);
    let refused = agent.text(
        "caption",
        json!({ "kind": "image", "path": red.to_str().expect("UTF-8"), "sha256": wrong }),
    );
    assert!(
        refused.contains(&sha) && refused.contains(&wrong),
        "{refused}"
    );
    let unknown = "a".repeat(64);
    let missing = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "image", "sha256": unknown }] }),
    );
    assert_eq!(
        missing["result"]["structuredContent"]["items"][0]["state"],
        "missing"
    );

    // An animated GIF under `image` is its first frame, not an error.
    let gif = media(
        &mdir,
        "anim.gif",
        &["-f", "lavfi", "-i", "testsrc=d=1:r=5:s=64x64"],
    );
    let animated = agent.tool(
        "caption",
        json!({ "kind": "image", "path": gif.to_str().expect("UTF-8") }),
    );
    assert_eq!(
        animated["result"]["structuredContent"]["state"], "done",
        "{animated}"
    );

    // An answer cut short is not a caption.
    fake.on(
        "POST",
        "/chat/completions",
        200,
        &openai_answer("Half a…", "length"),
    );
    let green = media(
        &mdir,
        "green.png",
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=green:s=64x64",
            "-frames:v",
            "1",
        ],
    );
    let cut = agent.tool(
        "caption",
        json!({ "kind": "image", "path": green.to_str().expect("UTF-8") }),
    );
    let item = &cut["result"]["structuredContent"];
    assert_eq!(item["state"], "failed", "{cut}");
    assert_eq!(item["class"], "rejected", "{cut}");
    assert!(
        item["error"].as_str().expect("an error").contains("cut"),
        "{cut}"
    );
    assert_eq!(counters(&sha_of(&green)), (0, 1, 1), "one ask, one failure");

    // The card sums the counters over every row: red, the GIF, and green.
    let mut admin = daemon.door("admin");
    admin.open();
    let card = admin.resource("mcp://status");
    assert_eq!(
        card["totals"],
        json!({ "hits": 2, "asks": 3, "failures": 1 }),
        "{card}"
    );

    // `forget` makes the next call do the work again, and takes the counters with the row.
    fake.on(
        "POST",
        "/chat/completions",
        200,
        &openai_answer("A red square.", "stop"),
    );
    let forgot = admin.tool("forget", json!({ "kind": "image", "sha256": sha }));
    assert_eq!(forgot["result"]["isError"], false, "{forgot}");
    let paid = fake.count("/chat/completions");
    let redone = agent.tool(
        "caption",
        json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
    );
    assert_eq!(
        redone["result"]["structuredContent"]["state"], "done",
        "{redone}"
    );
    assert_eq!(
        fake.count("/chat/completions"),
        paid + 1,
        "forgotten means paid again"
    );
    assert_eq!(
        counters(&sha),
        (0, 1, 0),
        "a forgotten row starts its counters over"
    );
    let card = admin.resource("mcp://status");
    assert_eq!(
        card["totals"],
        json!({ "hits": 0, "asks": 3, "failures": 1 }),
        "{card}"
    );
}

/// Test 7, the long half: submit to the gemini batch API, poll by listing, collect, close what
/// the provider forgot, and the piggyback on an unrelated call.
#[test]
fn a_batch_is_submitted_polled_collected_and_closed() {
    let daemon = daemon();
    let fake = Fake::start();
    let mut admin = wire_up(&daemon, &fake, "gemini", &["batch"]);
    let mut agent = daemon.connect();
    agent.open();
    let mdir = scratch().join("media-t7");
    let s1 = media(&mdir, "one.mp3", &["-f", "lavfi", "-i", "sine=f=500:d=1"]);
    let s2 = media(&mdir, "two.mp3", &["-f", "lavfi", "-i", "sine=f=700:d=1"]);
    let (sha1, sha2) = (sha_of(&s1), sha_of(&s2));

    // Two items go out as one provider batch, each keyed `<kind>/<sha256>`.
    fake.on(
        "POST",
        ":batchGenerateContent",
        200,
        &op("batches/b1", false),
    );
    let sent = agent.tool(
        "batch",
        json!({ "items": [
            { "kind": "speech", "path": s1.to_str().expect("UTF-8") },
            { "kind": "speech", "path": s2.to_str().expect("UTF-8") },
        ]}),
    );
    assert_eq!(sent["result"]["isError"], false, "{sent}");
    let replied = &sent["result"]["structuredContent"];
    assert_eq!(replied["batched"], 2, "{sent}");
    for item in replied["items"].as_array().expect("items") {
        assert_eq!(item["state"], "batched", "{sent}");
        assert!(
            item.get("since").is_some() && item.get("expires").is_some(),
            "{sent}"
        );
    }
    let submits = fake.requests(":batchGenerateContent");
    assert_eq!(submits.len(), 1, "one provider batch for two small items");
    let body: Value = mcp::serde_json::from_str(&submits[0].body).expect("JSON");
    let requests = body["batch"]["input_config"]["requests"]["requests"]
        .as_array()
        .expect("requests")
        .clone();
    let mut keys: Vec<String> = requests
        .iter()
        .map(|r| r["metadata"]["key"].as_str().expect("a key").to_owned())
        .collect();
    keys.sort();
    let mut ours = vec![format!("speech/{sha1}"), format!("speech/{sha2}")];
    ours.sort();
    assert_eq!(keys, ours, "{body}");
    assert!(requests[0]["request"]["contents"].is_array(), "{body}");

    // Freshly submitted means freshly polled: a lookup right away asks the provider nothing.
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "speech", "sha256": sha1 }] }),
    );
    assert_eq!(
        looked["result"]["structuredContent"]["items"][0]["state"],
        "batched"
    );
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(fake.count("/batches?"), 0, "no poll inside the 60 s");

    // A second open batch at the same provider: one listing must cover both.
    fake.on(
        "POST",
        ":batchGenerateContent",
        200,
        &op("batches/b2", false),
    );
    let s3 = media(&mdir, "three.mp3", &["-f", "lavfi", "-i", "sine=f=900:d=1"]);
    let sha3 = sha_of(&s3);
    let sent = agent.tool(
        "batch",
        json!({ "items": [{ "kind": "speech", "path": s3.to_str().expect("UTF-8") }] }),
    );
    assert_eq!(sent["result"]["structuredContent"]["batched"], 1, "{sent}");

    table()
        .execute("UPDATE batch SET polled = ?1", (hours_ago(2),))
        .expect("move time");
    fake.on(
        "GET",
        "/batches?",
        200,
        &listing(vec![op("batches/b1", false), op("batches/b2", false)]),
    );
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "speech", "sha256": sha1 }] }),
    );
    assert_eq!(
        looked["result"]["structuredContent"]["items"][0]["state"], "batched",
        "at once"
    );
    settle(|| fake.count("/batches?") == 1);
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(
        fake.count("/batches?"),
        1,
        "one listing for two open batches"
    );

    // b1 ends, with one item unanswered: the answered one lands, the missing one fails.
    fake.on(
        "GET",
        "/batches?",
        200,
        &listing(vec![op("batches/b1", true), op("batches/b2", false)]),
    );
    fake.on(
        "GET",
        "/batches/b1",
        200,
        &op_results(
            "batches/b1",
            vec![entry_ok(&format!("speech/{sha1}"), "Words.")],
        ),
    );
    table()
        .execute("UPDATE batch SET polled = ?1", (hours_ago(2),))
        .expect("move time");
    agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "speech", "sha256": sha1 }] }),
    );
    settle(|| {
        let looked = table()
            .query_row(
                "SELECT state FROM item WHERE sha256 = ?1",
                (&sha1,),
                |row| row.get::<_, String>(0),
            )
            .unwrap_or_default();
        looked == "done"
    });
    let looked = agent.tool(
        "lookup",
        json!({ "items": [
            { "kind": "speech", "sha256": sha1 },
            { "kind": "speech", "sha256": sha2 },
        ]}),
    );
    let items = looked["result"]["structuredContent"]["items"]
        .as_array()
        .expect("items")
        .clone();
    assert_eq!(items[0]["state"], "done", "{looked}");
    assert_eq!(items[0]["caption"], "Words.", "{looked}");
    assert_eq!(items[1]["state"], "failed", "{looked}");
    assert_eq!(items[1]["class"], "transient", "{looked}");
    assert_eq!(items[1]["step"], "collect", "{looked}");

    // `collect` answers at once with the counts, and the second batch lands behind it.
    fake.on(
        "GET",
        "/batches?",
        200,
        &listing(vec![op("batches/b2", true)]),
    );
    fake.on(
        "GET",
        "/batches/b2",
        200,
        &op_results(
            "batches/b2",
            vec![entry_ok(&format!("speech/{sha3}"), "Third.")],
        ),
    );
    let collected = admin.tool("collect", json!({}));
    assert_eq!(
        collected["result"]["structuredContent"]["batches"], 1,
        "{collected}"
    );
    settle(|| admin.resource("mcp://status")["open_batches"] == 0);
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "speech", "sha256": sha3 }] }),
    );
    assert_eq!(
        looked["result"]["structuredContent"]["items"][0]["caption"],
        "Third."
    );

    // A batch the provider stops listing is closed, its items failed, so open_batches reaches 0.
    fake.on(
        "POST",
        ":batchGenerateContent",
        200,
        &op("batches/b4", false),
    );
    let s4 = media(&mdir, "four.mp3", &["-f", "lavfi", "-i", "sine=f=300:d=1"]);
    let sha4 = sha_of(&s4);
    agent.tool(
        "batch",
        json!({ "items": [{ "kind": "speech", "path": s4.to_str().expect("UTF-8") }] }),
    );
    fake.on("GET", "/batches?", 200, &listing(vec![]));
    table()
        .execute(
            "UPDATE batch SET polled = ?1 WHERE id = 'batches/b4'",
            (hours_ago(2),),
        )
        .expect("move time");
    agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "speech", "sha256": sha4 }] }),
    );
    settle(|| admin.resource("mcp://status")["open_batches"] == 0);
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "speech", "sha256": sha4 }] }),
    );
    let item = &looked["result"]["structuredContent"]["items"][0];
    assert_eq!(item["state"], "failed", "{looked}");
    assert!(
        item["error"]
            .as_str()
            .expect("an error")
            .contains("no longer knows"),
        "{looked}"
    );

    // The piggyback: an unrelated call polls a batch submitted two hours ago and unpolled for one.
    fake.on(
        "POST",
        ":batchGenerateContent",
        200,
        &op("batches/b5", false),
    );
    let s5 = media(&mdir, "five.mp3", &["-f", "lavfi", "-i", "sine=f=350:d=1"]);
    agent.tool(
        "batch",
        json!({ "items": [{ "kind": "speech", "path": s5.to_str().expect("UTF-8") }] }),
    );
    fake.on(
        "GET",
        "/batches?",
        200,
        &listing(vec![op("batches/b5", false)]),
    );
    table()
        .execute(
            "UPDATE batch SET submitted = ?1, polled = ?1 WHERE id = 'batches/b5'",
            (hours_ago(2),),
        )
        .expect("move time");
    let before = fake.count("/batches?");
    agent.tool("list_kinds", json!({}));
    settle(|| fake.count("/batches?") == before + 1);
    assert_eq!(
        fake.count("/batches?"),
        before + 1,
        "the unrelated call polled behind its answer"
    );
}

/// Test 7, the caption half: the in-line poll before paying twice, its 60 s skip, and the ask
/// that leaves a running batch open.
#[test]
fn caption_checks_the_batch_before_paying_twice() {
    let daemon = daemon();
    let fake = Fake::start();
    let _admin = wire_up(&daemon, &fake, "gemini", &["synchronous", "batch"]);
    let mut agent = daemon.connect();
    agent.open();
    let mdir = scratch().join("media-t7c");

    // A finished batch is collected in line: the caption comes back paid for once.
    let s6 = media(&mdir, "six.mp3", &["-f", "lavfi", "-i", "sine=f=400:d=1"]);
    let sha6 = sha_of(&s6);
    fake.on(
        "POST",
        ":batchGenerateContent",
        200,
        &op("batches/b6", false),
    );
    agent.tool(
        "batch",
        json!({ "items": [{ "kind": "speech", "path": s6.to_str().expect("UTF-8") }] }),
    );
    fake.on(
        "GET",
        "/batches?",
        200,
        &listing(vec![op("batches/b6", true)]),
    );
    fake.on(
        "GET",
        "/batches/b6",
        200,
        &op_results(
            "batches/b6",
            vec![entry_ok(&format!("speech/{sha6}"), "From the batch.")],
        ),
    );
    table()
        .execute("UPDATE batch SET polled = ?1", (hours_ago(2),))
        .expect("move time");
    let now = agent.tool("caption", json!({ "kind": "speech", "sha256": sha6 }));
    let item = &now["result"]["structuredContent"];
    assert_eq!(item["state"], "done", "{now}");
    assert_eq!(item["caption"], "From the batch.", "{now}");
    assert_eq!(
        fake.count(":generateContent"),
        0,
        "paid once, through the batch"
    );

    // A batch still running does not hold the call: the synchronous model answers, the batch stays open.
    let s7 = media(&mdir, "seven.mp3", &["-f", "lavfi", "-i", "sine=f=450:d=1"]);
    let sha7 = sha_of(&s7);
    fake.on(
        "POST",
        ":batchGenerateContent",
        200,
        &op("batches/b7", false),
    );
    agent.tool(
        "batch",
        json!({ "items": [{ "kind": "speech", "path": s7.to_str().expect("UTF-8") }] }),
    );
    fake.on(
        "GET",
        "/batches?",
        200,
        &listing(vec![op("batches/b7", false)]),
    );
    table()
        .execute(
            "UPDATE batch SET polled = ?1 WHERE id = 'batches/b7'",
            (hours_ago(2),),
        )
        .expect("move time");
    fake.on("POST", ":generateContent", 200, &gemini_answer("Now."));
    let now = agent.tool("caption", json!({ "kind": "speech", "sha256": sha7 }));
    assert_eq!(
        now["result"]["structuredContent"]["caption"], "Now.",
        "{now}"
    );
    assert_eq!(fake.count(":generateContent"), 1);
    let open: i64 = table()
        .query_row(
            "SELECT COUNT(*) FROM batch WHERE id = 'batches/b7' AND closed IS NULL",
            (),
            |r| r.get(0),
        )
        .expect("count");
    assert_eq!(open, 1, "the running batch is left alone");

    // A batch polled within the last 60 s is not polled again: the ask goes out at once.
    let s8 = media(&mdir, "eight.mp3", &["-f", "lavfi", "-i", "sine=f=480:d=1"]);
    let sha8 = sha_of(&s8);
    fake.on(
        "POST",
        ":batchGenerateContent",
        200,
        &op("batches/b8", false),
    );
    agent.tool(
        "batch",
        json!({ "items": [{ "kind": "speech", "path": s8.to_str().expect("UTF-8") }] }),
    );
    let listings = fake.count("/batches?");
    let now = agent.tool("caption", json!({ "kind": "speech", "sha256": sha8 }));
    assert_eq!(now["result"]["structuredContent"]["state"], "done", "{now}");
    assert_eq!(
        fake.count("/batches?"),
        listings,
        "a fresh poll is not repeated"
    );
}

/// A model slower than the caller's patience: `caption` answers `working` with the hash rather
/// than holding the connection until the client gives up, the work goes on, and `lookup` collects
/// the caption when it lands. The model is asked once for the whole story.
#[test]
fn a_slow_model_answers_working_and_the_caption_lands_anyway() {
    let daemon = daemon();
    let fake = Fake::start();
    // Slower than the `wait` below and the preparation before it, also on a loaded machine, and
    // faster than this test's patience.
    fake.on_slow(
        "POST",
        "/chat/completions",
        200,
        &openai_answer("Worth the wait.", "stop"),
        std::time::Duration::from_secs(10),
    );
    let _admin = wire_up(&daemon, &fake, "openai", &["synchronous"]);
    let mut agent = daemon.connect();
    agent.open();
    let mdir = scratch().join("media-wait");
    let red = media(
        &mdir,
        "red.png",
        &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
    );
    let sha = sha_of(&red);

    let began = std::time::Instant::now();
    let answered = agent.tool(
        "caption",
        json!({ "kind": "image", "path": red.to_str().expect("UTF-8"), "wait": 1 }),
    );
    let item = &answered["result"]["structuredContent"];
    assert_eq!(item["state"], "working", "{answered}");
    assert_eq!(
        item["sha256"],
        json!(sha),
        "the hash to come back with: {item}"
    );
    // The parts are on disk, so the caller may delete the file whatever happens next.
    assert_eq!(item["needs_original"], false, "{item}");
    assert!(
        began.elapsed() < std::time::Duration::from_secs(10),
        "it waited for the model anyway"
    );

    // The ask was not cancelled: the caption lands, and `lookup` has it.
    let mut waited = std::time::Duration::ZERO;
    let caption = loop {
        std::thread::sleep(std::time::Duration::from_millis(200));
        waited += std::time::Duration::from_millis(200);
        let looked = agent.tool(
            "lookup",
            json!({ "items": [{ "kind": "image", "sha256": sha }] }),
        );
        let item = &looked["result"]["structuredContent"]["items"][0];
        if item["state"] == "done" {
            break item["caption"].as_str().expect("a caption").to_owned();
        }
        assert!(
            waited < std::time::Duration::from_secs(30),
            "the caption never landed: {item}"
        );
    };
    assert_eq!(caption, "Worth the wait.");
    assert_eq!(
        fake.count("/chat/completions"),
        1,
        "the model was asked once"
    );
}

/// `wait: 0` is the old behaviour, for a caller that can wait as long as the daemon will.
#[test]
fn wait_zero_holds_until_the_caption_is_there() {
    let daemon = daemon();
    let fake = Fake::start();
    fake.on_slow(
        "POST",
        "/chat/completions",
        200,
        &openai_answer("However long it takes.", "stop"),
        std::time::Duration::from_secs(2),
    );
    let _admin = wire_up(&daemon, &fake, "openai", &["synchronous"]);
    let mut agent = daemon.connect();
    agent.open();
    let mdir = scratch().join("media-wait0");
    let red = media(
        &mdir,
        "red.png",
        &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
    );

    let answered = agent.tool(
        "caption",
        json!({ "kind": "image", "path": red.to_str().expect("UTF-8"), "wait": 0 }),
    );
    let item = &answered["result"]["structuredContent"];
    assert_eq!(item["state"], "done", "{answered}");
    assert_eq!(item["caption"], "However long it takes.", "{item}");
}

/// A refusal is not a caption, however it arrives: a typed signal from the provider, or the token
/// the prompt tells a model to answer with when it will not describe a file at all.
///
/// The untyped case is the one that matters. A model that declines on policy answers 200 with
/// `finish_reason: stop` and ordinary prose - "I can't fulfill this request, as this image depicts
/// explicit adult content" was a real one here - and stored as a caption that sentence becomes the
/// file's permanent record, served as a hit ever after. Nothing in the response says otherwise, so
/// the prompt gives the refusal a place to declare itself and this checks that one token.
#[test]
fn a_refusal_is_a_failed_row_and_never_a_caption() {
    let refusals: &[(&str, Value, &str)] = &[
        (
            "the token the prompt asks for",
            openai_answer("CANNOT_DESCRIBE: this picture is explicit", "stop"),
            "explicit",
        ),
        (
            "the content filter",
            openai_answer("", "content_filter"),
            "content filter",
        ),
    ];
    for (what, answer, expected) in refusals {
        let daemon = daemon();
        let fake = Fake::start();
        fake.on("POST", "/chat/completions", 200, answer);
        let _admin = wire_up(&daemon, &fake, "openai", &["synchronous"]);
        let mut agent = daemon.connect();
        agent.open();
        let mdir = scratch().join("media-refusal");
        let red = media(
            &mdir,
            "red.png",
            &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
        );

        let answered = agent.tool(
            "caption",
            json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
        );
        let item = &answered["result"]["structuredContent"];
        assert_eq!(item["state"], "failed", "{what}: {item}");
        assert_eq!(item["class"], "rejected", "{what}: {item}");
        assert_eq!(item["step"], "ask", "{what}: {item}");
        assert!(
            item["error"].as_str().unwrap_or("").contains(expected),
            "{what}: the reason is not carried: {item}"
        );
        // No caption anywhere: not in the reply, and not stored to be served as a hit later.
        assert!(item.get("caption").is_none(), "{what}: {item}");
        let looked = agent.tool(
            "lookup",
            json!({ "items": [{ "kind": "image", "sha256": sha_of(&red) }] }),
        );
        let same = &looked["result"]["structuredContent"]["items"][0];
        assert_eq!(same["state"], "failed", "{what}: {same}");
        assert!(
            same.get("caption").is_none(),
            "{what}: a refusal was kept as a caption: {same}"
        );
        // The parts stay, so a retry against another model is one call by hash.
        assert_eq!(same["needs_original"], false, "{what}: {same}");
    }
}

/// The same, for the gemini dialect's own typed refusals: the prompt blocked before anything was
/// generated, and the answer stopped part-way for a reason that is not an ordinary ending.
#[test]
fn the_gemini_dialect_catches_its_own_refusals() {
    let refusals: &[(&str, Value, &str)] = &[
        (
            "a blocked prompt",
            json!({ "promptFeedback": { "blockReason": "PROHIBITED_CONTENT" } }),
            "PROHIBITED_CONTENT",
        ),
        (
            "a stopped answer",
            json!({ "candidates": [{ "finishReason": "SAFETY", "content": { "parts": [] } }] }),
            "SAFETY",
        ),
    ];
    for (what, answer, expected) in refusals {
        let daemon = daemon();
        let fake = Fake::start();
        fake.on("POST", ":generateContent", 200, answer);
        let _admin = wire_up(&daemon, &fake, "gemini", &["synchronous"]);
        let mut agent = daemon.connect();
        agent.open();
        let mdir = scratch().join("media-refusal-gemini");
        let red = media(
            &mdir,
            "red.png",
            &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
        );

        let answered = agent.tool(
            "caption",
            json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
        );
        let item = &answered["result"]["structuredContent"];
        assert_eq!(item["state"], "failed", "{what}: {item}");
        assert_eq!(item["class"], "rejected", "{what}: {item}");
        assert!(
            item["error"].as_str().unwrap_or("").contains(expected),
            "{what}: the reason is not carried: {item}"
        );
        assert!(item.get("caption").is_none(), "{what}: {item}");
    }
}

/// Test 8, first half: the retry rule. A connection the provider refuses is tried again, and a
/// held answer is not, because the provider may already have the request.
#[test]
fn a_refused_connection_is_retried_and_a_timeout_is_not() {
    // Refused twice, then served: the waits are 2 s and 8 s, so the caption lands after ~10 s.
    //
    // The window starts before preparation, because `caption` prepares before it asks. If
    // preparation takes p seconds, the attempts come at p, p + 2 and p + 10, so the window must
    // end after p + 2 and before p + 10. It is 9 s, which holds for any p under 7 s. At 3 s, and
    // later at 6 s, preparation on a loaded machine outlasted the window, the second attempt was
    // served, and only one wait happened.
    let daemon = daemon();
    let fake = Fake::start();
    fake.on(
        "POST",
        "/chat/completions",
        200,
        &openai_answer("Patience.", "stop"),
    );
    let _admin = wire_up(&daemon, &fake, "openai", &["synchronous"]);
    let mut agent = daemon.connect();
    agent.open();
    let mdir = scratch().join("media-t8a");
    let red = media(
        &mdir,
        "red.png",
        &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
    );
    fake.refuse_for(std::time::Duration::from_secs(9));
    let began = std::time::Instant::now();
    let answered = agent.tool(
        "caption",
        json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
    );
    assert_eq!(
        answered["result"]["structuredContent"]["state"], "done",
        "{answered}"
    );
    assert_eq!(
        answered["result"]["structuredContent"]["caption"],
        "Patience."
    );
    assert!(
        began.elapsed() >= std::time::Duration::from_secs(9),
        "the retries waited"
    );
    assert_eq!(
        fake.count("/chat/completions"),
        1,
        "the fake served the third attempt only"
    );
}

/// The other half of the retry rule: an answer the daemon gave up waiting for is reported at
/// once, with the fake reached exactly once.
#[test]
fn a_held_answer_fails_transient_and_is_not_retried() {
    let daemon = daemon_with(&[("MEDIACAPTION_ASK_TIMEOUT_MS", "1000")], false);
    let fake = Fake::start();
    fake.on_slow(
        "POST",
        "/chat/completions",
        200,
        &openai_answer("Too late.", "stop"),
        std::time::Duration::from_secs(4),
    );
    let _admin = wire_up(&daemon, &fake, "openai", &["synchronous"]);
    let mut agent = daemon.connect();
    agent.open();
    let mdir = scratch().join("media-t8b");
    let red = media(
        &mdir,
        "red.png",
        &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
    );
    let answered = agent.tool(
        "caption",
        json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
    );
    let item = &answered["result"]["structuredContent"];
    assert_eq!(item["state"], "failed", "{answered}");
    assert_eq!(item["class"], "transient", "{answered}");
    assert_eq!(item["step"], "ask", "{answered}");
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(
        fake.count("/chat/completions"),
        1,
        "a doubtful request is never repeated"
    );

    // And with the fake hung on a caption, `lookup` and the card still answer within a second:
    // the reads are never gated on the network.
    let slow = std::thread::spawn({
        let path = red.to_str().expect("UTF-8").to_owned();
        let mut conn = daemon.connect();
        move || {
            conn.open();
            conn.tool("caption", json!({ "kind": "image", "path": path }))
        }
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    let began = std::time::Instant::now();
    let sha = sha_of(&red);
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "image", "sha256": sha }] }),
    );
    let card = agent.resource("mcp://status");
    assert!(
        began.elapsed() < std::time::Duration::from_secs(1),
        "reads never wait"
    );
    let state = looked["result"]["structuredContent"]["items"][0]["state"].clone();
    assert!(state == "working" || state == "failed", "{looked}");
    assert!(card["ffmpeg"].is_boolean(), "{card}");
    let _ = slow.join();
}

/// Test 8, second half: a failure keeps the parts, the client deletes early and recovers by
/// hash, and a poll that fails leaves the items batched with the problem named.
#[test]
fn a_failed_item_keeps_its_parts_and_recovers_by_hash() {
    let daemon = daemon();
    let fake = Fake::start();
    fake.on(
        "POST",
        "/chat/completions",
        401,
        &json!({ "error": { "message": "bad key" } }),
    );
    let _admin = wire_up(&daemon, &fake, "openai", &["synchronous", "batch"]);
    let mut agent = daemon.connect();
    agent.open();
    let mdir = scratch().join("media-t8c");
    let red = media(
        &mdir,
        "red.png",
        &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
    );
    let sha = sha_of(&red);

    // Blocked at ask: the parts stay, so the failure does not need the original.
    let answered = agent.tool(
        "caption",
        json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
    );
    let item = &answered["result"]["structuredContent"];
    assert_eq!(item["state"], "failed", "{answered}");
    assert_eq!(item["class"], "blocked", "{answered}");
    assert_eq!(item["step"], "ask", "{answered}");
    assert_eq!(item["needs_original"], false, "{answered}");
    assert!(item.get("expires").is_some(), "{answered}");
    assert!(
        data_dir()
            .join("parts")
            .join(format!("{sha}-image"))
            .is_dir()
    );

    // The client deletes the original - that early delete is the whole reason to keep parts -
    // and runs the item again by hash, through the batch API.
    std::fs::remove_file(&red).expect("the client deletes early");
    fake.on("POST", "/files", 200, &json!({ "id": "file-1" }));
    fake.on(
        "POST",
        "/batches",
        200,
        &json!({ "id": "batch_1", "status": "validating" }),
    );
    let sent = agent.tool(
        "batch",
        json!({ "items": [{ "kind": "image", "sha256": sha }] }),
    );
    assert_eq!(
        sent["result"]["structuredContent"]["items"][0]["state"], "batched",
        "{sent}"
    );

    // The batch ends; the answers were paid for and are collected, even out of an expired batch.
    let line = json!({
        "custom_id": format!("image/{sha}"),
        "response": { "status_code": 200, "body": openai_answer("Recovered.", "stop") },
        "error": null,
    });
    fake.on(
        "GET",
        "/batches?",
        200,
        &json!({
            "data": [{ "id": "batch_1", "status": "expired", "output_file_id": "file-2" }],
            "has_more": false,
        }),
    );
    fake.on(
        "GET",
        "/batches/batch_1",
        200,
        &json!({
            "id": "batch_1", "status": "expired", "output_file_id": "file-2",
        }),
    );
    fake.on(
        "GET",
        "/files/file-2/content",
        200,
        &Value::String(format!("{line}\n")),
    );
    table()
        .execute("UPDATE batch SET polled = ?1", (hours_ago(2),))
        .expect("move time");
    agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "image", "sha256": sha }] }),
    );
    settle(|| {
        agent.tool(
            "lookup",
            json!({ "items": [{ "kind": "image", "sha256": sha }] }),
        )["result"]["structuredContent"]["items"][0]["state"]
            == "done"
    });
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "image", "sha256": sha }] }),
    );
    assert_eq!(
        looked["result"]["structuredContent"]["items"][0]["caption"],
        "Recovered."
    );
}

/// Test 8, the poll faults: a failed listing is a problem, not a failed batch; a 503 clears on
/// the next working poll; a 404 on the results closes the batch.
#[test]
fn a_failed_poll_names_its_problem_and_a_404_closes() {
    let daemon = daemon();
    let fake = Fake::start();
    let _admin = wire_up(&daemon, &fake, "gemini", &["batch"]);
    let mut agent = daemon.connect();
    agent.open();
    let mdir = scratch().join("media-t8d");
    let s9 = media(&mdir, "nine.mp3", &["-f", "lavfi", "-i", "sine=f=520:d=1"]);
    let sha9 = sha_of(&s9);
    fake.on(
        "POST",
        ":batchGenerateContent",
        200,
        &op("batches/b9", false),
    );
    agent.tool(
        "batch",
        json!({ "items": [{ "kind": "speech", "path": s9.to_str().expect("UTF-8") }] }),
    );

    // The listing fails: the provider is still working, so the items stay batched, carrying the
    // problem so a person sees the bad key or the outage.
    fake.on(
        "GET",
        "/batches?",
        503,
        &json!({ "error": { "message": "down for lunch" } }),
    );
    table()
        .execute("UPDATE batch SET polled = ?1", (hours_ago(2),))
        .expect("move time");
    agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "speech", "sha256": sha9 }] }),
    );
    settle(|| {
        let problem: Option<String> = table()
            .query_row(
                "SELECT problem FROM batch WHERE id = 'batches/b9'",
                (),
                |r| r.get(0),
            )
            .unwrap_or(None);
        problem.is_some()
    });
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "speech", "sha256": sha9 }] }),
    );
    let item = &looked["result"]["structuredContent"]["items"][0];
    assert_eq!(item["state"], "batched", "{looked}");
    assert!(
        item["problem"].as_str().expect("a problem").contains("503"),
        "{looked}"
    );

    // The next working poll clears it.
    fake.on(
        "GET",
        "/batches?",
        200,
        &listing(vec![op("batches/b9", false)]),
    );
    table()
        .execute("UPDATE batch SET polled = ?1", (hours_ago(2),))
        .expect("move time");
    agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "speech", "sha256": sha9 }] }),
    );
    settle(|| {
        let problem: Option<String> = table()
            .query_row(
                "SELECT problem FROM batch WHERE id = 'batches/b9'",
                (),
                |r| r.get(0),
            )
            .unwrap_or(None);
        problem.is_none()
    });

    // The listing says ended, the batch itself answers 404: the provider no longer knows it.
    fake.on(
        "GET",
        "/batches?",
        200,
        &listing(vec![op("batches/b9", true)]),
    );
    fake.on(
        "GET",
        "/batches/b9",
        404,
        &json!({ "error": { "message": "not found" } }),
    );
    table()
        .execute("UPDATE batch SET polled = ?1", (hours_ago(2),))
        .expect("move time");
    agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "speech", "sha256": sha9 }] }),
    );
    settle(|| agent.resource("mcp://status")["open_batches"] == 0);
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "speech", "sha256": sha9 }] }),
    );
    let item = &looked["result"]["structuredContent"]["items"][0];
    assert_eq!(item["state"], "failed", "{looked}");
    assert_eq!(item["step"], "collect", "{looked}");
    assert!(
        item["error"]
            .as_str()
            .expect("an error")
            .contains("no longer knows"),
        "{looked}"
    );
}

/// Test 8, discarding: dropping parts makes a retry need the original; dropping the caption
/// makes the item unknown; parts past their expiry go on the next read.
#[test]
fn discard_and_expiry_let_go_exactly_what_they_name() {
    let daemon = daemon();
    let fake = Fake::start();
    fake.on(
        "POST",
        "/chat/completions",
        400,
        &json!({ "error": { "message": "not for me" } }),
    );
    let _admin = wire_up(&daemon, &fake, "openai", &["synchronous", "batch"]);
    let mut agent = daemon.connect();
    agent.open();
    let mdir = scratch().join("media-t8e");
    let red = media(
        &mdir,
        "red.png",
        &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
    );
    let sha = sha_of(&red);

    // A rejected item keeps its parts; `discard` drops them, and the retry then needs the file.
    agent.tool(
        "caption",
        json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
    );
    let dropped = agent.tool(
        "discard",
        json!({ "items": [{ "kind": "image", "sha256": sha }] }),
    );
    let item = &dropped["result"]["structuredContent"]["items"][0];
    assert_eq!(item["state"], "failed", "{dropped}");
    assert_eq!(item["needs_original"], true, "{dropped}");
    assert!(
        !data_dir()
            .join("parts")
            .join(format!("{sha}-image"))
            .exists()
    );
    let sent = agent.tool(
        "batch",
        json!({ "items": [{ "kind": "image", "sha256": sha }] }),
    );
    let item = &sent["result"]["structuredContent"]["items"][0];
    assert_eq!(item["state"], "failed", "{sent}");
    assert_eq!(
        item["needs_original"], true,
        "nothing to submit from: {sent}"
    );
    assert_eq!(fake.count("/files"), 0, "nothing was uploaded");

    // `discard` with `drop_caption` forgets a finished item entirely.
    fake.on(
        "POST",
        "/chat/completions",
        200,
        &openai_answer("Green.", "stop"),
    );
    let green = media(
        &mdir,
        "green.png",
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=green:s=64x64",
            "-frames:v",
            "1",
        ],
    );
    let sha_green = sha_of(&green);
    agent.tool(
        "caption",
        json!({ "kind": "image", "path": green.to_str().expect("UTF-8") }),
    );
    agent.tool(
        "discard",
        json!({ "items": [{ "kind": "image", "sha256": sha_green }], "drop_caption": true }),
    );
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "image", "sha256": sha_green }] }),
    );
    assert_eq!(
        looked["result"]["structuredContent"]["items"][0]["state"],
        "missing"
    );

    // Parts whose 72 hours ran out are deleted by the next reader.
    fake.on(
        "POST",
        "/chat/completions",
        401,
        &json!({ "error": { "message": "bad key" } }),
    );
    let blue = media(
        &mdir,
        "blue.png",
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=64x64",
            "-frames:v",
            "1",
        ],
    );
    let sha_blue = sha_of(&blue);
    agent.tool(
        "caption",
        json!({ "kind": "image", "path": blue.to_str().expect("UTF-8") }),
    );
    assert!(
        data_dir()
            .join("parts")
            .join(format!("{sha_blue}-image"))
            .is_dir()
    );
    table()
        .execute(
            "UPDATE item SET expires = ?1 WHERE sha256 = ?2",
            (hours_ago(1), &sha_blue),
        )
        .expect("move time");
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "image", "sha256": sha_blue }] }),
    );
    let item = &looked["result"]["structuredContent"]["items"][0];
    assert_eq!(item["state"], "failed", "{looked}");
    assert_eq!(item["needs_original"], true, "{looked}");
    assert!(
        !data_dir()
            .join("parts")
            .join(format!("{sha_blue}-image"))
            .exists()
    );
}

/// Test 10, first race: three connections on the same new item cost one model request. The
/// caption goes first and holds the claim through its ask; the batch waits and finds the caption;
/// the lookup never waits and answers what the table said at that moment.
#[test]
fn three_connections_on_one_item_pay_once() {
    let daemon = daemon();
    let fake = Fake::start();
    fake.on_slow(
        "POST",
        "/chat/completions",
        200,
        &openai_answer("Same.", "stop"),
        std::time::Duration::from_millis(500),
    );
    let _admin = wire_up(&daemon, &fake, "openai", &["synchronous", "batch"]);
    let mdir = scratch().join("media-t10");
    let red = media(
        &mdir,
        "red.png",
        &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
    );
    let sha = sha_of(&red);
    let path = red.to_str().expect("UTF-8").to_owned();

    let (caption, batch, looked) = std::thread::scope(|s| {
        let capturer = s.spawn(|| {
            let mut conn = daemon.connect();
            conn.open();
            conn.tool("caption", json!({ "kind": "image", "path": path }))
        });
        std::thread::sleep(std::time::Duration::from_millis(150));
        let batcher = s.spawn(|| {
            let mut conn = daemon.connect();
            conn.open();
            conn.tool(
                "batch",
                json!({ "items": [{ "kind": "image", "path": red.to_str().expect("UTF-8") }] }),
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        let looker = s.spawn(|| {
            let mut conn = daemon.connect();
            conn.open();
            conn.tool(
                "lookup",
                json!({ "items": [{ "kind": "image", "sha256": sha.clone() }] }),
            )
        });
        (
            capturer.join().expect("caption"),
            batcher.join().expect("batch"),
            looker.join().expect("lookup"),
        )
    });

    assert_eq!(
        caption["result"]["structuredContent"]["caption"], "Same.",
        "{caption}"
    );
    let batched_item = &batch["result"]["structuredContent"]["items"][0];
    assert_eq!(
        batched_item["state"], "done",
        "the batch met the finished row: {batch}"
    );
    assert_eq!(batched_item["caption"], "Same.", "{batch}");
    let state = looked["result"]["structuredContent"]["items"][0]["state"].clone();
    assert!(
        state == "missing" || state == "working" || state == "done",
        "a lookup never says anything else: {looked}"
    );
    assert_eq!(fake.count("/chat/completions"), 1, "one payment");
    assert_eq!(fake.count("/files"), 0, "nothing was submitted");
}

/// Test 10, second race: `batch` prepares an item, and before it submits, `caption` takes the
/// reservation and asks. The batch then submits nothing for it, and the item is done, not
/// batched.
#[test]
fn caption_takes_a_reservation_from_a_running_batch() {
    let daemon = daemon();
    let fake = Fake::start();
    fake.on(
        "POST",
        "/chat/completions",
        200,
        &openai_answer("Stolen.", "stop"),
    );
    fake.on("POST", "/files", 200, &json!({ "id": "file-1" }));
    fake.on(
        "POST",
        "/batches",
        200,
        &json!({ "id": "batch_s", "status": "validating" }),
    );
    let _admin = wire_up(&daemon, &fake, "openai", &["synchronous", "batch"]);
    let mdir = scratch().join("media-t10b");
    // The batch meets the picture first (the items are claimed in sorted order, image before
    // video) and then spends a while preparing the clip, which is the window the caption uses.
    let red = media(
        &mdir,
        "red.png",
        &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
    );
    let clip = media(
        &mdir,
        "clip.mkv",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=d=4:s=640x480",
            "-f",
            "lavfi",
            "-i",
            "sine=d=4",
            "-c:v",
            "mpeg4",
            "-c:a",
            "libmp3lame",
            "-shortest",
        ],
    );
    let sha_red = sha_of(&red);

    let (batch, caption) = std::thread::scope(|s| {
        let batcher = s.spawn(|| {
            let mut conn = daemon.connect();
            conn.open();
            conn.tool(
                "batch",
                json!({ "items": [
                    { "kind": "image", "path": red.to_str().expect("UTF-8") },
                    { "kind": "video", "path": clip.to_str().expect("UTF-8") },
                ]}),
            )
        });
        // By now the batch has prepared and reserved the picture and is grinding the clip.
        std::thread::sleep(std::time::Duration::from_millis(400));
        let capturer = s.spawn(|| {
            let mut conn = daemon.connect();
            conn.open();
            conn.tool(
                "caption",
                json!({ "kind": "image", "sha256": sha_red.clone() }),
            )
        });
        (
            batcher.join().expect("batch"),
            capturer.join().expect("caption"),
        )
    });

    assert_eq!(
        caption["result"]["structuredContent"]["caption"], "Stolen.",
        "{caption}"
    );
    let items = batch["result"]["structuredContent"]["items"]
        .as_array()
        .expect("items")
        .clone();
    assert_eq!(
        items[0]["state"], "done",
        "the item is done, not batched: {batch}"
    );
    assert_eq!(
        items[1]["state"], "batched",
        "the clip went out as planned: {batch}"
    );
    let uploads = fake.requests("/files");
    assert_eq!(uploads.len(), 1, "one upload, for the one remaining item");
    assert!(
        !uploads[0].body.contains(&sha_red),
        "the stolen item was not submitted: {}",
        uploads[0].body.len()
    );
}

/// Test 11: `forget` on an item mid-ask waits its turn, then removes the row, and the next call
/// pays again.
#[test]
fn forget_waits_for_the_claim_and_then_removes() {
    let daemon = daemon();
    let fake = Fake::start();
    fake.on_slow(
        "POST",
        "/chat/completions",
        200,
        &openai_answer("Slow.", "stop"),
        std::time::Duration::from_millis(400),
    );
    let _admin = wire_up(&daemon, &fake, "openai", &["synchronous"]);
    let mdir = scratch().join("media-t11");
    let red = media(
        &mdir,
        "red.png",
        &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
    );
    let sha = sha_of(&red);

    let (caption, forgot) = std::thread::scope(|s| {
        let capturer = s.spawn(|| {
            let mut conn = daemon.connect();
            conn.open();
            conn.tool(
                "caption",
                json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        let forgetter = s.spawn(|| {
            let mut admin = daemon.door("admin");
            admin.open();
            admin.tool("forget", json!({ "kind": "image", "sha256": sha.clone() }))
        });
        (
            capturer.join().expect("caption"),
            forgetter.join().expect("forget"),
        )
    });
    assert_eq!(
        caption["result"]["structuredContent"]["state"], "done",
        "{caption}"
    );
    let said = forgot["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    assert!(said.contains("forgot"), "{said}");

    let mut agent = daemon.connect();
    agent.open();
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "image", "sha256": sha }] }),
    );
    assert_eq!(
        looked["result"]["structuredContent"]["items"][0]["state"], "missing",
        "{looked}"
    );
    let again = agent.tool(
        "caption",
        json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
    );
    assert_eq!(
        again["result"]["structuredContent"]["state"], "done",
        "{again}"
    );
    assert_eq!(
        fake.count("/chat/completions"),
        2,
        "forgotten means paid again"
    );
}

/// Test 12: the closed loops. A rejection keeps the parts; a later `batch` call polls an older
/// open batch; and the start-up walk sweeps what a crash left, before the first request.
#[test]
fn the_loops_close_after_rejections_and_restarts() {
    let sha_ghost = "b".repeat(64);
    {
        let daemon = daemon();
        let fake = Fake::start();
        fake.on(
            "POST",
            "/chat/completions",
            400,
            &json!({ "error": { "message": "not for me" } }),
        );
        let _admin = wire_up(&daemon, &fake, "openai", &["synchronous", "batch"]);
        let mut agent = daemon.connect();
        agent.open();
        let mdir = scratch().join("media-t12");
        let red = media(
            &mdir,
            "red.png",
            &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
        );
        let sha = sha_of(&red);

        // Rejected at ask: class rejected, parts kept, because the client may already have
        // deleted the original on our needs_original: false.
        let answered = agent.tool(
            "caption",
            json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
        );
        let item = &answered["result"]["structuredContent"];
        assert_eq!(item["class"], "rejected", "{answered}");
        assert_eq!(item["needs_original"], false, "{answered}");
        assert!(
            data_dir()
                .join("parts")
                .join(format!("{sha}-image"))
                .is_dir()
        );

        // A later `batch` call for another item polls an older open batch behind its answer.
        fake.on("POST", "/files", 200, &json!({ "id": "file-1" }));
        fake.on(
            "POST",
            "/batches",
            200,
            &json!({ "id": "batch_a", "status": "validating" }),
        );
        let green = media(
            &mdir,
            "green.png",
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=64x64",
                "-frames:v",
                "1",
            ],
        );
        agent.tool(
            "batch",
            json!({ "items": [{ "kind": "image", "path": green.to_str().expect("UTF-8") }] }),
        );
        fake.on(
            "GET",
            "/batches?",
            200,
            &json!({
                "data": [{ "id": "batch_a", "status": "in_progress" }], "has_more": false,
            }),
        );
        table()
            .execute(
                "UPDATE batch SET polled = ?1 WHERE id = 'batch_a'",
                (hours_ago(2),),
            )
            .expect("move time");
        fake.on(
            "POST",
            "/batches",
            200,
            &json!({ "id": "batch_b", "status": "validating" }),
        );
        let blue = media(
            &mdir,
            "blue.png",
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=64x64",
                "-frames:v",
                "1",
            ],
        );
        agent.tool(
            "batch",
            json!({ "items": [{ "kind": "image", "path": blue.to_str().expect("UTF-8") }] }),
        );
        settle(|| fake.count("/batches?") >= 1);
        assert!(
            fake.count("/batches?") >= 1,
            "the batch call polled the older batch"
        );

        // What a crash leaves behind: an unfinished .new, parts beside a done row, and a
        // prepared row whose call is gone.
        fake.on(
            "POST",
            "/chat/completions",
            200,
            &openai_answer("Yellow.", "stop"),
        );
        let yellow = media(
            &mdir,
            "yellow.png",
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=yellow:s=64x64",
                "-frames:v",
                "1",
            ],
        );
        let sha_yellow = sha_of(&yellow);
        agent.tool(
            "caption",
            json!({ "kind": "image", "path": yellow.to_str().expect("UTF-8") }),
        );
        let parts = data_dir().join("parts");
        std::fs::create_dir_all(parts.join("junk.new")).expect("a leftover .new");
        std::fs::create_dir_all(parts.join(format!("{sha_yellow}-image")))
            .expect("leftover done parts");
        std::fs::create_dir_all(parts.join(format!("{sha_ghost}-image"))).expect("ghost parts");
        table()
            .execute(
                "INSERT INTO item (kind, sha256, name, state, reserved, expires, created, updated)
                 VALUES ('image', ?1, 'ghost.png', 'prepared', 'call-99', ?2, ?3, ?3)",
                (
                    &sha_ghost,
                    net::Stamp::from_unix(net::Stamp::now().unix() + 3600).iso(),
                    hours_ago(0),
                ),
            )
            .expect("a prepared row whose call died");
    }

    // The next start walks before it answers: the .new and the done leftovers go, and the dead
    // reservation reads as a stopped call.
    let daemon = daemon_with(&[], true);
    let mut agent = daemon.connect();
    agent.open();
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "image", "sha256": sha_ghost }] }),
    );
    let item = &looked["result"]["structuredContent"]["items"][0];
    assert_eq!(item["state"], "failed", "{looked}");
    assert_eq!(item["step"], "submit", "{looked}");
    assert!(
        item["error"]
            .as_str()
            .expect("an error")
            .contains("ended before sending"),
        "{looked}"
    );
    let parts = data_dir().join("parts");
    assert!(!parts.join("junk.new").exists(), "the .new was swept");
    let leftover: Vec<String> = std::fs::read_dir(&parts)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains("-image"))
                .collect()
        })
        .unwrap_or_default();
    assert!(
        leftover
            .iter()
            .all(|name| !name.starts_with(&"b".repeat(8)) || name.starts_with(&sha_ghost)),
        "{leftover:?}"
    );
}

/// Test 13: `inspect` returns the record behind an item - the prompt as sent, the settings, the
/// parts with their sizes, the request with the media scrubbed, and the response without nulls.
#[test]
fn inspect_returns_the_record_and_never_the_bytes() {
    let daemon = daemon();
    let fake = Fake::start();
    fake.on(
        "POST",
        "/chat/completions",
        200,
        &openai_answer("A red square.", "stop"),
    );
    let _admin = wire_up(&daemon, &fake, "openai", &["synchronous"]);
    let mut agent = daemon.connect();
    agent.open();
    let mdir = scratch().join("media-t13");
    let red = media(
        &mdir,
        "red.png",
        &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
    );
    let sha = sha_of(&red);
    agent.tool(
        "caption",
        json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
    );

    let inspected = agent.tool(
        "inspect",
        json!({ "items": [{ "kind": "image", "sha256": sha }] }),
    );
    assert_eq!(inspected["result"]["isError"], false, "{inspected}");
    let record = &inspected["result"]["structuredContent"]["items"][0];
    assert!(
        record["prompt"]
            .as_str()
            .expect("the prompt")
            .contains("search index")
    );
    assert_eq!(record["settings"]["long_edge"], 512, "{record}");
    let part = &record["parts"][0];
    assert_eq!(part["name"], "image.jpg", "{record}");
    assert!(part["bytes"].as_u64().expect("bytes") > 0, "{record}");
    assert_eq!(part["width"], 64, "{record}");
    assert_eq!(part["height"], 64, "{record}");
    let content = record["request"]["messages"][0]["content"]
        .as_array()
        .expect("content")
        .clone();
    assert_eq!(content[0], json!({ "part": "image.jpg" }), "{record}");
    assert_eq!(record["model_version"], "fake-openai-9", "{record}");
    assert_eq!(record["response"]["usage"]["total_tokens"], 30, "{record}");
    // The nulls the fake sent are gone, and no base64 is anywhere in the record.
    assert!(
        record["response"].get("system_fingerprint").is_none(),
        "{record}"
    );
    let whole = inspected.to_string();
    assert!(!whole.contains("base64,"), "no media bytes in a record");
    let asked = record["asked"].as_str().expect("asked");
    let answered = record["answered"].as_str().expect("answered");
    assert!(asked <= answered, "{record}");

    // A failed item shows its failed attempt; an unknown hash is missing.
    fake.on(
        "POST",
        "/chat/completions",
        401,
        &json!({ "error": { "message": "bad key" } }),
    );
    let green = media(
        &mdir,
        "green.png",
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=green:s=64x64",
            "-frames:v",
            "1",
        ],
    );
    let sha_green = sha_of(&green);
    agent.tool(
        "caption",
        json!({ "kind": "image", "path": green.to_str().expect("UTF-8") }),
    );
    let inspected = agent.tool(
        "inspect",
        json!({ "items": [{ "kind": "image", "sha256": sha_green }] }),
    );
    let record = &inspected["result"]["structuredContent"]["items"][0];
    assert_eq!(record["state"], "failed", "{inspected}");
    assert_eq!(record["class"], "blocked", "{inspected}");
    assert!(
        record["request"]["messages"].is_array(),
        "the attempt is recorded: {inspected}"
    );
    let unknown = "c".repeat(64);
    let inspected = agent.tool(
        "inspect",
        json!({ "items": [{ "kind": "image", "sha256": unknown }] }),
    );
    assert_eq!(
        inspected["result"]["structuredContent"]["items"][0]["state"],
        "missing"
    );
}

/// Test 14: the journal. Info tells the story, debug adds the claims, the level survives a
/// restart, and no caption, prompt, or media bytes ever land in it.
#[test]
fn the_journal_gates_its_levels_and_keeps_secrets_out() {
    let sha_marker;
    {
        let daemon = daemon();
        let fake = Fake::start();
        fake.on(
            "POST",
            "/chat/completions",
            200,
            &openai_answer("Purple caption text.", "stop"),
        );
        let mut admin = wire_up(&daemon, &fake, "openai", &["synchronous"]);
        let mut agent = daemon.connect();
        agent.open();
        let mdir = scratch().join("media-t14");
        let red = media(
            &mdir,
            "red.png",
            &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
        );
        sha_marker = sha_of(&red);

        // At the default level the story is there and the mechanism is not.
        agent.tool(
            "caption",
            json!({ "kind": "image", "path": red.to_str().expect("UTF-8") }),
        );
        let log = daemon.stderr();
        assert!(log.contains("<6>prepared kind=image"), "{log}");
        assert!(log.contains("<6>done kind=image"), "{log}");
        assert!(log.contains(&sha_marker), "the hash finds the item's story");
        assert!(!log.contains("<7>"), "no debug at info: {log}");

        // Debug adds the claims; back at info they stop; the card shows the level.
        admin.tool("set_journal", json!({ "level": "debug" }));
        let green = media(
            &mdir,
            "green.png",
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=64x64",
                "-frames:v",
                "1",
            ],
        );
        agent.tool(
            "caption",
            json!({ "kind": "image", "path": green.to_str().expect("UTF-8") }),
        );
        let log = daemon.stderr();
        assert!(log.contains("<7>claim taken key=item:image/"), "{log}");
        assert_eq!(admin.resource("mcp://status")["journal"], "debug");
        admin.tool("set_journal", json!({ "level": "info" }));
        let quiet_mark = daemon.stderr().matches("<7>").count();
        let blue = media(
            &mdir,
            "blue.png",
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=64x64",
                "-frames:v",
                "1",
            ],
        );
        agent.tool(
            "caption",
            json!({ "kind": "image", "path": blue.to_str().expect("UTF-8") }),
        );
        assert_eq!(
            daemon.stderr().matches("<7>").count(),
            quiet_mark,
            "debug stopped"
        );

        // At trace, the journal still carries no caption text, no prompt, and no media bytes.
        admin.tool("set_journal", json!({ "level": "trace" }));
        let purple = media(
            &mdir,
            "purple.png",
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=purple:s=64x64",
                "-frames:v",
                "1",
            ],
        );
        agent.tool(
            "caption",
            json!({ "kind": "image", "path": purple.to_str().expect("UTF-8") }),
        );
        let log = daemon.stderr();
        assert!(
            log.contains("ffmpeg"),
            "trace shows the command lines: {log}"
        );
        assert!(
            !log.contains("Purple caption text"),
            "no caption in the journal"
        );
        assert!(!log.contains("search index"), "no prompt in the journal");
        assert!(!log.contains("base64,"), "no media bytes in the journal");
    }

    // The level is a setting, so it survives a restart.
    let daemon = daemon_with(&[], true);
    let mut admin = daemon.door("admin");
    admin.open();
    assert_eq!(admin.resource("mcp://status")["journal"], "trace");
}

/// The table as the daemon made it before the counters, verbatim, so the upgrade test starts from
/// what a person's file holds.
const OLD_SCHEMA: &str = "
CREATE TABLE item (
  kind     TEXT NOT NULL,
  sha256   TEXT NOT NULL,
  name     TEXT NOT NULL,
  state    TEXT NOT NULL,
  reserved TEXT,
  batch    TEXT,
  expires  TEXT,
  model    TEXT,
  caption  TEXT,
  step     TEXT, class TEXT, error TEXT,
  prompt   TEXT, settings TEXT, parts TEXT,
  provider TEXT, dialect TEXT, model_version TEXT,
  request  TEXT, response TEXT,
  asked    TEXT, answered TEXT,
  created  TEXT NOT NULL, updated TEXT NOT NULL,
  PRIMARY KEY (kind, sha256));
CREATE TABLE batch (
  id        TEXT PRIMARY KEY,
  provider  TEXT NOT NULL, model TEXT NOT NULL, dialect TEXT NOT NULL,
  submitted TEXT NOT NULL, polled TEXT NOT NULL, closed TEXT,
  problem   TEXT,
  extra     TEXT);
";

/// Test 15: a table made before the counters is upgraded in place, its rows kept and served; a
/// table from a later daemon is refused, and the card says so.
#[test]
fn an_older_table_is_upgraded_and_a_newer_one_refused() {
    let sha = "d".repeat(64);
    let daemon = daemon_over(|| {
        std::fs::create_dir_all(data_dir()).expect("the data dir");
        let old = rusqlite::Connection::open(data_dir().join("captions.sqlite")).expect("a table");
        old.execute_batch(OLD_SCHEMA).expect("the old shape");
        old.execute(
            "INSERT INTO item (kind, sha256, name, state, model, caption, created, updated)
             VALUES ('image', ?1, 'old.jpg', 'done', 'Gemini/g', 'An old caption.',
                     '2026-08-01T00:00:00Z', '2026-08-01T00:00:00Z')",
            (&sha,),
        )
        .expect("a row");
    });
    let mut agent = daemon.connect();
    agent.open();
    let looked = agent.tool(
        "lookup",
        json!({ "items": [{ "kind": "image", "sha256": sha }] }),
    );
    assert_eq!(
        looked["result"]["structuredContent"]["items"][0]["caption"], "An old caption.",
        "{looked}"
    );
    assert_eq!(counters(&sha), (1, 0, 0), "the old row counts from now on");
    let version: i64 = table()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("the version");
    assert_eq!(version, 1);
    let mut admin = daemon.door("admin");
    admin.open();
    let card = admin.resource("mcp://status");
    assert_eq!(
        card["totals"],
        json!({ "hits": 1, "asks": 0, "failures": 0 }),
        "{card}"
    );
    drop(daemon);

    let daemon = daemon_over(|| {
        std::fs::create_dir_all(data_dir()).expect("the data dir");
        let newer =
            rusqlite::Connection::open(data_dir().join("captions.sqlite")).expect("a table");
        newer.execute_batch(OLD_SCHEMA).expect("some shape");
        newer
            .pragma_update(None, "user_version", 9)
            .expect("a version from the future");
    });
    let mut admin = daemon.door("admin");
    admin.open();
    let card = admin.resource("mcp://status");
    let problem = card["problem"].as_str().expect("a problem on the card");
    assert!(
        problem.contains("version 9") && problem.contains("knows only 1"),
        "{card}"
    );
}
