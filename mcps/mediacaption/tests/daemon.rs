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

use mcp::json;
use mcp::testing::{Conn, Daemon};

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
    // A wiped slate per test: the lock is held, so nothing else is using these directories.
    let _ = std::fs::remove_dir_all(config_dir());
    let _ = std::fs::remove_dir_all(data_dir());
    Alone {
        daemon: Daemon::start(env!("CARGO_BIN_EXE_mediacaptiond"), "mediacaption"),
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
    assert_eq!(doors[1][0..2], ["admin", "mcp-mediacaption-admin"], "{said}");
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
        ["batch", "caption", "discard", "inspect", "list_kinds", "lookup"],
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
        assert!(
            !admin_names.contains(name),
            "`{name}` is on both doors"
        );
    }
}

/// Test 3, the half with no network in it: the status card answers with no provider set up, and
/// reports whether ffmpeg is here. The half with a hung provider arrives with the dialect step.
#[test]
fn the_status_card_answers_with_nothing_set_up() {
    let daemon = daemon();
    let mut conn = daemon.connect();
    conn.open();

    let card = conn.resource("mcp://status");
    assert_eq!(card["providers"], json!([]), "{card}");
    assert_eq!(card["slots"], json!([]), "{card}");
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
        assert_eq!(image["long_edge"], 1024, "{listed}");
        assert_eq!(image["quality"], 80, "{listed}");
        assert!(image["prompt"].as_str().expect("a prompt").contains("search index"));
        let tables = &listed["result"]["structuredContent"];
        assert!(tables["sample_rates"].as_array().expect("rates").contains(&json!(44100)));
        assert!(tables["bitrates_above_24000"].as_array().expect("rates").contains(&json!(320)));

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
        assert!(refused.contains("64") && refused.contains("8000"), "{refused}");
        let refused = admin.text("update_kind", json!({ "kind": "speech", "sample_rate": 20000 }));
        assert!(refused.contains("20000") && refused.contains("22050"), "{refused}");

        // Reset brings the shipped default back.
        let reset = admin.tool("reset_kind", json!({ "kind": "image" }));
        assert_eq!(reset["result"]["isError"], false, "{reset}");
        let card = admin.resource("mcp://status");
        let image = kind_on_card(&card, "image");
        assert_eq!(image["long_edge"], 1024, "{card}");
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
        card["problem"].as_str().is_some_and(|p| p.contains("quality")),
        "{card}"
    );
    assert_eq!(kind_on_card(&card, "image")["quality"], 80, "the default stands: {card}");
    let repaired = admin.tool("update_kind", json!({ "kind": "image", "quality": 90 }));
    assert_eq!(repaired["result"]["isError"], false, "{repaired}");
    let card = admin.resource("mcp://status");
    assert!(card.get("problem").is_none(), "{card}");
    assert_eq!(kind_on_card(&card, "image")["quality"], 90, "{card}");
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
            "url": "http://127.0.0.1:9/v1", "models": ["m1", "m2"],
        }),
    );
    assert_eq!(added["result"]["isError"], false, "{added}");

    // A name typed in another case reaches the same provider, and the card shows the slot.
    let chosen = admin.tool(
        "update_slot",
        json!({ "slot": "now", "provider": "fake", "model": "m1" }),
    );
    assert_eq!(chosen["result"]["isError"], false, "{chosen}");
    let card = admin.resource("mcp://status");
    assert_eq!(
        card["slots"],
        json!([{ "slot": "now", "provider": "Fake", "model": "m1" }]),
        "{card}"
    );

    // A model the provider does not offer is refused.
    let refused = admin.text(
        "update_slot",
        json!({ "slot": "batch", "provider": "Fake", "model": "nope" }),
    );
    assert!(refused.contains("model list"), "{refused}");

    // Dropping the chosen model from the list empties the slot, and the reply says so.
    let narrowed = admin.tool("update_provider", json!({ "provider": "FAKE", "models": ["m2"] }));
    assert_eq!(narrowed["result"]["isError"], false, "{narrowed}");
    let said = narrowed["result"]["content"][0]["text"].as_str().expect("text");
    assert!(said.contains("emptied the now slot"), "{said}");
    let card = admin.resource("mcp://status");
    assert_eq!(card["slots"], json!([]), "{card}");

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
    assert_eq!(card["providers"], json!([]), "{card}");
    assert_eq!(card["slots"], json!([]), "{card}");
}
