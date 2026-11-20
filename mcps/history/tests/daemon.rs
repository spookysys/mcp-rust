//! Integration tests for the history backend, each driving the real binary over a real socket.
//!
//! Each child receives isolated home and XDG directories through `Daemon::with_env`.
//! The parent process keeps its environment unchanged. Startup detection reads only the synthetic stores from `fixtures.rs`.
//! The daemon writes its own settings, so tests exercise the same detection path as a first start.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, Once};

use mcp::testing::{Conn, Daemon};
use mcp::{Value, json};

#[path = "fixtures.rs"]
mod fixtures;

use fixtures::{
    AGY_ANSWERED, AGY_SAID, CLAUDE_ANSWERED, CLAUDE_SAID, CODEX_ANSWERED, CODEX_CONTINUED,
    CODEX_SAID, CODEX_SUB, OPENCODE_ANSWERED, OPENCODE_SAID, Stores,
};

/// A daemon, and the lock that makes this test the only one running.
///
/// Tests share a fixture directory. Hold the lock until the daemon stops so another test cannot replace its files.
struct Alone {
    daemon: Daemon,
    stores: Stores,
    _held: MutexGuard<'static, ()>,
}

impl std::ops::Deref for Alone {
    type Target = Daemon;

    fn deref(&self) -> &Daemon {
        &self.daemon
    }
}

/// The scratch tree: a home directory, and the two XDG directories under it.
fn scratch() -> PathBuf {
    mcp::testing::run_dir(env!("CARGO_TARGET_TMPDIR"), "history-tests")
}

fn daemon() -> Alone {
    spawn(true, || {})
}

/// Start a daemon over a freshly built tree. `wipe` clears the previous daemon's settings, index and
/// archive, which is what a test about an install wants; a test about a restart keeps them.
fn spawn(wipe: bool, before: impl FnOnce()) -> Alone {
    static PREPARED: Once = Once::new();
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    let held = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let root = scratch();
    PREPARED.call_once(|| {
        let _ = std::fs::remove_dir_all(&root);
    });

    if wipe {
        let _ = std::fs::remove_dir_all(root.join("config"));
        let _ = std::fs::remove_dir_all(root.join("cache"));
        let _ = std::fs::remove_dir_all(root.join("archive"));
    }
    before();

    // The index is in the data directory under the home directory, which `Stores::build` makes again.
    // A restart keeps it, so it waits outside while the stores are rebuilt.
    let index = root.join("home/.local/share/mcp-history");
    let aside = root.join("index-aside");
    let _ = std::fs::remove_dir_all(&aside);
    if !wipe && index.exists() {
        std::fs::rename(&index, &aside).expect("the index set aside");
    }
    let stores = Stores::build(&root.join("home"));
    if aside.exists() {
        std::fs::rename(&aside, &index).expect("the index put back");
    }
    // A stand-in for `opencode`, first on the daemon's PATH. The archive runs `opencode session
    // delete`, and the real command talks to the OpenCode service of whoever runs the tests. The
    // stand-in only writes down how it was called.
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).expect("a bin directory");
    let stand_in = bin.join("opencode");
    std::fs::write(
        &stand_in,
        "#!/bin/sh\necho \"$@\" >> \"$HOME/opencode-calls\"\n",
    )
    .expect("the stand-in");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755))
        .expect("the stand-in");
    let path = PathBuf::from(format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    ));
    let daemon = Daemon::with_env(
        env!("CARGO_BIN_EXE_historyd"),
        "history",
        &[
            ("HOME", &root.join("home")),
            ("XDG_DATA_HOME", &root.join("home/.local/share")),
            ("XDG_CACHE_HOME", &root.join("cache")),
            ("XDG_CONFIG_HOME", &root.join("config")),
            ("PATH", &path),
            ("CLAUDE_CONFIG_DIR", &root.join("home/.claude")),
            ("CODEX_HOME", &root.join("home/.codex")),
            (
                "ANTIGRAVITY_HOME",
                &root.join("home/.gemini/antigravity-cli"),
            ),
        ],
    );
    Alone {
        daemon,
        stores,
        _held: held,
    }
}

/// Read what has changed and wait for it, the way an agent does before its first search.
fn indexed(conn: &mut Conn) -> String {
    conn.text("refresh", json!({ "wait": 60 }))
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

/// One field of a tool's structured answer. The lib sends the data twice, and this reads the copy a
/// client parses rather than the one a model reads.
fn data(reply: &Value) -> Value {
    reply["result"]["structuredContent"].clone()
}

fn hits(conn: &mut Conn, query: &str, extra: Value) -> Vec<Value> {
    let mut args = json!({ "query": query });
    for (key, value) in extra.as_object().cloned().unwrap_or_default() {
        args[key] = value;
    }
    data(&conn.tool("search", args))["hits"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

// ---- what each door is for -------------------------------------------------------------------------

/// The reading door is the one an agent gets, so its tools are the ones an agent needs and no tool
/// on it writes anything outside this daemon's own cache. A door that cannot write anywhere is a
/// rule held by the door, not by a sentence in a description.
///
/// One exception is the person's own: while the archive is on, every walk of the histories moves
/// what is due, and `refresh` starts a walk. The tool changes when the archive runs, never what it
/// moves, which the person set on the admin door.
#[test]
fn the_reading_door_offers_reading_and_nothing_that_reaches_out() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();

    assert_eq!(
        tool_names(&mut conn),
        [
            "continue_command",
            "find_chats",
            "list_chats",
            "read_chat",
            "refresh",
            "search",
        ]
    );

    let listed = conn.list_all("tools/list", "tools");
    for tool in &listed {
        let name = tool["name"].as_str().expect("a name");
        assert_eq!(tool["annotations"]["destructiveHint"], false, "{name}");
        assert_eq!(tool["annotations"]["openWorldHint"], false, "{name}");
        // `refresh` writes the index, which is a cache. Everything else only reads.
        assert_eq!(
            tool["annotations"]["readOnlyHint"],
            name != "refresh",
            "{name}"
        );
    }
}

/// The two doors serve different work, so they say different things. A client that arrived at the
/// settings door should not be told to begin by searching a history it cannot search.
#[test]
fn each_door_says_what_it_is_for() {
    let alone = daemon();
    let mut reading = alone.connect();
    reading.open();
    let mut admin = alone.door("admin");
    admin.open();

    let reading_says = reading.instructions().expect("instructions").to_owned();
    let admin_says = admin.instructions().expect("instructions").to_owned();
    assert!(reading_says.contains("find_chats"), "{reading_says}");
    assert!(admin_says.contains("where each"), "{admin_says}");
    assert_ne!(reading_says, admin_says);

    assert!(tool_names(&mut reading).contains(&"search".to_owned()));
    assert!(!tool_names(&mut admin).contains(&"search".to_owned()));
}

// ---- finding where the histories are ---------------------------------------------------------------

/// The install path: nobody has pointed the daemon anywhere, so it looks in the places each client
/// uses and writes down what it found. This is also what makes a fresh install useful without a
/// person doing anything.
#[test]
fn an_install_finds_every_client_where_it_keeps_its_history() {
    let alone = daemon();
    let mut conn = alone.door("admin");
    conn.open();

    let card = conn.resource("mcp://status");
    let clients = card["clients"].as_array().expect("clients on the card");
    assert_eq!(clients.len(), 4);
    for client in clients {
        let name = client["client"].as_str().expect("a name");
        assert_eq!(client["path"], alone.stores_path(name), "{name}");
        assert_eq!(client["autodetect"], true, "{name}");
    }
}

/// The settings the daemon writes on first start are its own file, and what it found is what it wrote:
/// pointing a client at a path nobody chose is how a search later answers about the wrong store.
#[test]
fn the_paths_it_found_are_the_ones_it_saved() {
    let alone = daemon();
    let mut conn = alone.door("admin");
    conn.open();

    let saved: Value = serde_json::from_str(
        &std::fs::read_to_string(scratch().join("config/mcp-history/clients.json"))
            .expect("the settings file"),
    )
    .expect("JSON");
    assert_eq!(
        saved["clients"]["opencode"]["path"],
        alone.stores.opencode_db().to_string_lossy().as_ref()
    );
    assert_eq!(
        saved["clients"]["claude"]["path"],
        alone.stores.claude_dir().to_string_lossy().as_ref()
    );
}

/// Autodetect writes nothing: it fills a box for a person to look at, and `set_client` is what
/// keeps. A detector that saved what it guessed would move somebody's path without them seeing it.
#[test]
fn autodetect_proposes_and_saving_is_a_separate_step() {
    let alone = daemon();
    let mut conn = alone.door("admin");
    conn.open();
    let before = std::fs::read_to_string(scratch().join("config/mcp-history/clients.json"))
        .expect("the settings file");

    let found = data(&conn.tool("detect", json!({})));

    let after = std::fs::read_to_string(scratch().join("config/mcp-history/clients.json"))
        .expect("the settings file");
    assert_eq!(before, after, "detect wrote to the settings file");

    let findings = found["found"].as_array().expect("findings");
    assert_eq!(findings.len(), 4);
    for finding in findings {
        assert_eq!(finding["found"], true, "{finding}");
        assert!(
            finding["sessions"].as_i64().expect("a count") > 0,
            "{finding}"
        );
    }
}

/// Only the clients whose checkbox was ticked are looked for. A button that looked for all four
/// would fill in a box for a client whose path somebody had deliberately set by hand.
#[test]
fn autodetect_looks_at_the_clients_it_is_told_to() {
    let alone = daemon();
    let mut conn = alone.door("admin");
    conn.open();

    let found = data(&conn.tool("detect", json!({ "clients": ["agy"] })));
    let findings = found["found"].as_array().expect("findings");
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0]["client"], "agy");
}

/// A path that is not this client's store is saved anyway and answered about, because a person
/// pointing the daemon at a store on another disk should not have to fight a validation rule. What
/// they do get is the reason it could not be read.
#[test]
fn a_path_that_is_not_a_store_is_saved_and_said_so() {
    let alone = daemon();
    let mut conn = alone.door("admin");
    conn.open();

    let wrong = alone.stores.root.join("nowhere");
    let answer = conn.text(
        "set_client",
        json!({ "client": "claude", "path": wrong.to_string_lossy() }),
    );
    assert!(answer.contains("not there"), "{answer}");

    let card = conn.resource("mcp://status");
    let claude = card["clients"]
        .as_array()
        .expect("clients")
        .iter()
        .find(|one| one["client"] == "claude")
        .expect("claude on the card");
    assert_eq!(claude["path"], wrong.to_string_lossy().as_ref());
    assert_eq!(claude["there"], "not there");
}

// ---- finding what was said ------------------------------------------------------------------------

/// Every one of the four stores is read, and each one's words are found. A reader that quietly
/// skipped a client would leave a search that looks like it works and answers with three quarters
/// of the history.
#[test]
fn a_search_finds_what_was_said_in_every_one_of_the_four() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    for (client, said) in [
        ("opencode", OPENCODE_SAID),
        ("claude", CLAUDE_SAID),
        ("codex", CODEX_SAID),
        ("agy", AGY_SAID),
    ] {
        let found = hits(&mut conn, said, json!({}));
        assert!(
            found.iter().any(|hit| hit["client"] == client),
            "`{said}` was not found in {client}: {found:?}"
        );
    }
}

/// What the model answered is found too, which is what makes a search useful for "what did we decide
/// about this" rather than only "when did I ask".
#[test]
fn what_the_model_answered_is_found_as_well() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    for (client, answered) in [
        ("opencode", OPENCODE_ANSWERED),
        ("claude", CLAUDE_ANSWERED),
        ("codex", CODEX_ANSWERED),
        ("agy", AGY_ANSWERED),
    ] {
        let found = hits(&mut conn, answered, json!({}));
        assert!(
            found
                .iter()
                .any(|hit| hit["client"] == client && hit["who"] == "assistant"),
            "`{answered}` was not found in {client}: {found:?}"
        );
    }
}

/// A hit says which conversation it is in, where that conversation ran, and when - which is what
/// turns "somewhere this was mentioned" into something somebody can go and read.
#[test]
fn a_hit_says_which_conversation_and_where_it_ran() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let found = hits(&mut conn, OPENCODE_SAID, json!({}));
    let hit = &found[0];
    assert_eq!(hit["client"], "opencode");
    assert_eq!(hit["session"], "ses_fixture_main");
    assert_eq!(hit["title"], "Socket tuning");
    assert_eq!(hit["directory"], "/home/you/work/app");
    assert_eq!(hit["who"], "user");
    assert_eq!(hit["turn"], 1);
    assert!(
        hit["when"].as_str().expect("a time").contains('+'),
        "a time on the wire carries its offset: {hit}"
    );
    assert!(
        hit["said"]
            .as_str()
            .expect("what was said")
            .contains("socket"),
        "{hit}"
    );
}

/// A tool call and what it printed are searchable, which is where an error message somebody half
/// remembers actually lives.
#[test]
fn what_a_command_printed_is_searchable() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let found = hits(&mut conn, "Recv-Q", json!({}));
    assert!(
        found
            .iter()
            .any(|hit| hit["client"] == "opencode" && hit["who"] == "tool"),
        "{found:?}"
    );
}

/// The harness sends its instructions as a turn spoken by the user, and the model thinks in a field
/// beside its answer. None of that is what anybody said, and indexing it would put the same AGENTS.md
/// in every conversation, so a search for anything in it would answer with the whole machine.
#[test]
fn the_instructions_and_the_reasoning_are_not_searchable() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    for never in [
        // Codex's own instructions, sent again on every turn.
        "skills_instructions",
        // The `session_meta` line, which carries them again.
        "You are Codex.",
        // The AGENTS.md instructions, which Codex sends as a turn spoken by the user.
        "AGENTS.md",
        // What the model thought before it answered, in two of the four.
        "thing to check",
        "summary sheet",
    ] {
        let found = hits(&mut conn, never, json!({}));
        assert!(found.is_empty(), "`{never}` was indexed: {found:?}");
    }
}

/// A subagent's turns are marked and left out of an ordinary search, and there when they are asked
/// for. There are a great many of them and they are rarely what a person means.
#[test]
fn a_subagents_turns_are_marked_and_left_out_by_default() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let ordinary = hits(&mut conn, CODEX_SUB, json!({}));
    assert!(ordinary.is_empty(), "{ordinary:?}");

    let asked = hits(&mut conn, CODEX_SUB, json!({ "sub": true }));
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0]["sub"], true);
    assert_eq!(asked[0]["client"], "codex");
}

/// A file holds several turns and each one is a hit of its own, because a search wants the turn it
/// matched rather than the whole conversation around it.
#[test]
fn every_turn_of_a_conversation_is_searchable_on_its_own() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let said = hits(&mut conn, OPENCODE_SAID, json!({}));
    let answered = hits(&mut conn, OPENCODE_ANSWERED, json!({}));
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(answered.len(), 1, "{answered:?}");
    assert_ne!(said[0]["turn"], answered[0]["turn"]);
}

/// A search can be narrowed to one client, one directory and one stretch of time. Without that, a
/// machine with four histories answers every question with four histories' worth of hits.
#[test]
fn a_search_can_be_narrowed() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let claude_only = hits(&mut conn, "the", json!({ "client": "claude" }));
    assert!(!claude_only.is_empty());
    assert!(claude_only.iter().all(|hit| hit["client"] == "claude"));

    let elsewhere = hits(
        &mut conn,
        OPENCODE_SAID,
        json!({ "directory": "/home/you/work/other" }),
    );
    assert!(elsewhere.is_empty(), "{elsewhere:?}");
    let here = hits(
        &mut conn,
        OPENCODE_SAID,
        json!({ "directory": "/home/you/work/app" }),
    );
    assert_eq!(here.len(), 1, "{here:?}");

    // Codex's conversation is from the third of October, and Claude's from the first.
    let later = hits(
        &mut conn,
        "the",
        json!({ "since": "2026-10-03", "client": "codex" }),
    );
    let earlier = hits(
        &mut conn,
        "the",
        json!({ "until": "2026-10-02", "client": "codex" }),
    );
    assert!(!later.is_empty(), "the codex turns are from the third");
    assert!(earlier.is_empty(), "{earlier:?}");
}

/// Every word has to be in the turn, and the last one may be unfinished, which is what a search box
/// means and what a person typing a word expects to see before they finish it.
#[test]
fn every_word_must_be_there_and_the_last_one_may_be_unfinished() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    assert_eq!(hits(&mut conn, "socket quieter", json!({})).len(), 1);
    assert!(hits(&mut conn, "socket quieter nonsense", json!({})).is_empty());
    assert_eq!(
        hits(&mut conn, "quie", json!({})).len(),
        1,
        "a word being typed"
    );
}

/// A search with no words in it is answered with a sentence rather than a fault from FTS5's own
/// language, which is what a person typing punctuation deserves.
#[test]
fn a_search_with_no_words_in_it_answers_with_a_sentence() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let reply = conn.tool("search", json!({ "query": "???" }));
    assert_eq!(reply["result"]["isError"], true);
    let said = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("a message");
    assert!(said.contains("no words"), "{said}");
}

/// Point every client at a directory that is not there, before the daemon starts: a first start
/// with no history yet, rather than a broken settings file.
fn nothing_to_read() {
    let missing = scratch().join("no-history-here");
    let mut clients = serde_json::Map::new();
    for name in ["opencode", "claude", "codex", "agy"] {
        clients.insert(
            name.to_owned(),
            json!({ "path": missing.display().to_string(), "autodetect": false }),
        );
    }
    let dir = scratch().join("config/mcp-history");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("clients.json"),
        json!({ "clients": clients }).to_string(),
    )
    .unwrap();
}

/// A search reads what the index has not caught up with, so an index with nothing in it is no
/// longer an empty answer: the sources are asked, and the answer says where the turns came from.
#[test]
fn a_search_on_an_empty_index_reads_the_sources() {
    let alone = spawn(true, nothing_to_read);
    let mut conn = alone.connect();
    conn.open();
    // The startup walk reads nothing, so the index stays empty. Pointing a client at its store
    // starts no walk.
    indexed(&mut conn);
    let mut admin = alone.door("admin");
    admin.open();
    admin.text(
        "set_client",
        json!({ "client": "opencode", "path": alone.stores.opencode_db().to_string_lossy() }),
    );

    let answer = data(&conn.tool("search", json!({ "query": "socket" })));
    let found = answer["hits"].as_array().expect("hits");
    assert!(!found.is_empty(), "{answer:#?}");
    let fresh = answer["fresh"].as_str().expect("where the turns came from");
    assert!(fresh.contains("read from"), "{fresh}");
}

/// Nothing indexed and nothing readable either: that is the one case where a search says the index
/// is empty rather than that the word was not found. Those are two different answers.
#[test]
fn a_search_with_nothing_indexed_and_nothing_readable_says_so() {
    let alone = spawn(true, nothing_to_read);
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let answer = data(&conn.tool("search", json!({ "query": "socket" })));
    let note = answer["note"].as_str().expect("a note");
    assert!(note.contains("Nothing has been indexed"), "{note}");
}

/// A conversation Codex continued lives in more than one file: the file after the first carries the
/// same id and only the turns from where that one stopped. All of them are the conversation, so a
/// search finds what was said in any of them and reading it shows all of it.
///
/// Both halves of this are the same bug. Reading each file as a conversation of its own put them in
/// one row by id, so the row held whichever file was read last, and a search for something said in
/// the other file found nothing. It also meant the conversation was read again on every walk, since
/// each file was newer than the stamp the file before it had just been written under; that half is
/// what `a_second_read_with_nothing_changed_finds_nothing_to_do` catches now that this conversation
/// is in the fixture.
#[test]
fn a_conversation_continued_into_another_file_is_one_conversation() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    for said in [CODEX_SAID, CODEX_CONTINUED] {
        let found = hits(&mut conn, said, json!({ "client": "codex" }));
        assert_eq!(found.len(), 1, "`{said}`: {found:?}");
        assert_eq!(
            found[0]["session"], "01a00000-fixture",
            "`{said}`: {found:?}"
        );
    }

    let read = conn.text(
        "read_chat",
        json!({ "client": "codex", "session": "01a00000-fixture", "chars": 400 }),
    );
    assert!(read.contains(CODEX_SAID), "{read}");
    assert!(read.contains(CODEX_CONTINUED), "{read}");
}

// ---- which conversation it was --------------------------------------------------------------------

/// The roll-up is the answer to "where did we talk about this": one row per conversation, with how
/// many times each came up, so a person picks one before reading any of them.
#[test]
fn find_chats_rolls_the_matches_up_per_conversation() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let answer = data(&conn.tool("find_chats", json!({ "query": "the" })));
    let chats = answer["chats"].as_array().expect("chats");
    assert!(chats.len() > 1, "{chats:?}");
    for chat in chats {
        assert!(chat["matches"].as_i64().expect("a count") > 0, "{chat}");
        assert!(chat["title"].as_str().is_some(), "{chat}");
        // One row per conversation, not per hit.
        assert_ne!(chat["session"], "", "{chat}");
    }
    let sessions: Vec<&str> = chats
        .iter()
        .filter_map(|chat| chat["session"].as_str())
        .collect();
    let mut unique = sessions.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), sessions.len(), "a conversation came up twice");
}

#[test]
fn conversation_clues_can_span_turns_but_obey_role_filters() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    // The user mentions power; the assistant mentions the handler in a separate turn.
    let answer = data(&conn.tool(
        "find_chats",
        json!({"query":"power handler", "client":"codex"}),
    ));
    let chats = answer["chats"].as_array().expect("chats");
    assert_eq!(chats.len(), 1, "{answer}");
    assert!(chats[0]["evidence"].as_array().unwrap().len() >= 2);
    assert!(hits(&mut conn, "power handler", json!({"client":"codex"})).is_empty());
    let filtered = data(&conn.tool(
        "find_chats",
        json!({"query":"power handler", "client":"codex", "role":"user"}),
    ));
    assert!(filtered["chats"].as_array().unwrap().is_empty());
    for response in [&answer, &filtered] {
        assert!(
            response["coverage"]["scope"]
                .as_str()
                .unwrap()
                .contains("ChatGPT web")
        );
        assert_eq!(response["coverage"]["refresh_running"], false);
        assert_eq!(response["coverage"]["clients"].as_array().unwrap().len(), 4);
        assert!(
            response["coverage"]["refresh_errors"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

/// A conversation the client never named is called by its opening words, which is what somebody
/// remembers about it.
#[test]
fn a_conversation_nobody_named_is_called_by_what_was_asked_first() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let answer = data(&conn.tool("find_chats", json!({ "query": "deploy script" })));
    let chat = &answer["chats"][0];
    assert_eq!(chat["client"], "claude");
    assert_eq!(chat["session"], "unnamed-fixture");
    assert_eq!(chat["title"], "where does the deploy script put the logs");
}

/// The newest change is first, and a conversation with nothing readable in it is left out rather
/// than sitting at the top of the list for ever.
#[test]
fn list_chats_is_newest_first_and_leaves_the_empty_out() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let answer = data(&conn.tool("list_chats", json!({})));
    let chats = answer["chats"].as_array().expect("chats");
    assert_eq!(
        chats.len(),
        6,
        "six conversations across the four clients: {chats:#?}"
    );

    let times: Vec<i64> = chats
        .iter()
        .map(|chat| {
            net::tz::parse(chat["updated"].as_str().expect("a wall clock with offset"))
                .unwrap()
                .instant()
                .unix()
        })
        .collect();
    let mut sorted = times.clone();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(times, sorted, "not newest first");

    // The subagent's file is a conversation of its own in Codex, and it is not in this list.
    assert!(
        !chats
            .iter()
            .any(|chat| chat["session"] == "01a00001-fixture"),
        "{chats:#?}"
    );
}

// ---- reading one back -----------------------------------------------------------------------------

/// The whole point of finding a conversation is reading the part that matters, and the answer opens
/// with the two lines that carry on with it.
#[test]
fn read_chat_gives_the_turns_in_order_and_the_lines_that_continue_it() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let said = conn.text(
        "read_chat",
        json!({ "client": "opencode", "session": "ses_fixture_main" }),
    );
    assert!(said.contains("OpenCode - Socket tuning"), "{said}");
    assert!(said.contains("/home/you/work/app"), "{said}");
    assert!(
        said.contains("cd -- /home/you/work/app && opencode --session ses_fixture_main"),
        "{said}"
    );
    let asked = said.find(OPENCODE_SAID).expect("the question");
    let answered = said.find(OPENCODE_ANSWERED).expect("the answer");
    assert!(asked < answered, "the turns came back out of order: {said}");
}

/// Reading comes from the client's own store rather than from the index, so what comes back is what
/// is on disk now. A turn written a second ago, which no walk has read yet, still reads.
#[test]
fn read_chat_reads_the_store_and_not_the_index() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    // Nothing has been indexed for this conversation at all.
    let fresh = alone.stores.claude_dir().join("-home-you-work-other");
    let file = fresh.join("unnamed-fixture.jsonl");
    let mut text = std::fs::read_to_string(&file).expect("the transcript");
    text.push('\n');
    text.push_str(
        &json!({
            "type": "assistant", "isSidechain": false, "cwd": "/home/you/work/other",
            "timestamp": "2026-10-02T09:00:09.000Z",
            "message": { "role": "assistant", "content": [
                { "type": "text", "text": "and the second run is in run.log" }
            ] },
        })
        .to_string(),
    );
    std::fs::write(&file, text).expect("the transcript");

    let said = conn.text(
        "read_chat",
        json!({ "client": "claude", "session": "unnamed-fixture" }),
    );
    assert!(said.contains("and the second run is in run.log"), "{said}");

    // A search reads what the index has not caught up with, so it sees the same turn, and says where
    // it came from.
    let found = hits(&mut conn, "run.log", json!({}));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0]["session"], "unnamed-fixture");
}

/// A turn written after the index was built is found, numbered as the conversation numbers it, and
/// the search that found it writes nothing: the index is the walk's to change, not a reader's.
#[test]
fn a_search_reads_what_the_index_has_not_caught_up_with_and_writes_nothing() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    // How many turns the index holds for this conversation, so that the new turn's number can be
    // checked against the conversation's own counting rather than against a fixed guess.
    let chats = data(&conn.tool("list_chats", json!({ "client": "claude" })));
    let indexed_turns = chats["chats"]
        .as_array()
        .expect("chats")
        .iter()
        .find(|chat| chat["session"] == "unnamed-fixture")
        .expect("the conversation")["turns"]
        .as_i64()
        .expect("turns");

    let file = alone
        .stores
        .claude_dir()
        .join("-home-you-work-other/unnamed-fixture.jsonl");
    let mut text = std::fs::read_to_string(&file).expect("the transcript");
    text.push('\n');
    text.push_str(
        &json!({
            "type": "assistant", "isSidechain": false, "cwd": "/home/you/work/other",
            "timestamp": "2026-10-02T09:00:11.000Z",
            "message": { "role": "assistant", "content": [
                { "type": "text", "text": "a very new turn about quixotry" }
            ] },
        })
        .to_string(),
    );
    std::fs::write(&file, text).expect("the transcript");

    let index = scratch().join("home/.local/share/mcp-history/index.sqlite");
    let before = std::fs::metadata(&index)
        .expect("the index")
        .modified()
        .unwrap();

    let answer = data(&conn.tool("search", json!({ "query": "quixotry" })));
    let found = answer["hits"].as_array().expect("hits");
    assert_eq!(found.len(), 1, "the new turn, found once: {answer:#?}");
    assert_eq!(found[0]["session"], "unnamed-fixture");
    // The turns before it are indexed, so this one is the next number in the conversation.
    assert_eq!(found[0]["turn"], indexed_turns + 1, "{answer:#?}");
    let fresh = answer["fresh"].as_str().expect("where the turn came from");
    assert!(fresh.contains("read from"), "{fresh}");

    // A conversation read from a cursor adds to what the index holds rather than replacing it: the
    // turn that was indexed before the new one is still found.
    let older = hits(&mut conn, "deploy", json!({}));
    assert!(
        older.iter().any(|hit| hit["session"] == "unnamed-fixture"),
        "the already indexed turn is still found: {older:#?}"
    );

    // Nothing was written: the index is the same file it was a moment ago. A search starts no walk,
    // and the timer's next walk is minutes away.
    let after = std::fs::metadata(&index)
        .expect("the index")
        .modified()
        .unwrap();
    assert_eq!(before, after, "a search must not write the index");
}

/// A conversation that its source rewrote since the index read it is read whole by a search, so its
/// new text is found before the next walk, and the index's old rows for it stay out of that answer.
#[test]
fn a_search_reads_a_rewritten_conversation_whole() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let file = alone
        .stores
        .claude_dir()
        .join("-home-you-work-app/claude-fixture.jsonl");
    std::fs::write(
        &file,
        format!(
            "{}\n",
            json!({
                "type": "user", "isSidechain": false, "cwd": "/home/you/work/app",
                "sessionId": "claude-fixture", "timestamp": "2026-10-01T09:10:00.000Z",
                "message": { "role": "user", "content": "rewritten around the zeppelinmarker" },
            })
        ),
    )
    .expect("the rewritten transcript");

    let answer = data(&conn.tool("search", json!({ "query": "zeppelinmarker" })));
    let found = answer["hits"].as_array().expect("hits");
    assert_eq!(found.len(), 1, "{answer:#?}");
    assert_eq!(found[0]["turn"], 1, "{answer:#?}");
    let fresh = answer["fresh"].as_str().expect("where the turn came from");
    assert!(!fresh.contains("rewritten"), "{fresh}");
    let old = hits(&mut conn, CLAUDE_ANSWERED, json!({}));
    assert!(
        old.iter().all(|hit| hit["session"] != "claude-fixture"),
        "{old:#?}"
    );
}

/// Reading the same conversation fresh twice does not count a turn twice: the second read starts
/// where the index stopped, so what it finds is the whole new stretch, each turn once.
#[test]
fn a_second_search_does_not_count_a_new_turn_twice() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let file = alone
        .stores
        .claude_dir()
        .join("-home-you-work-other/unnamed-fixture.jsonl");
    let add = |text: &mut String, said: &str, at: &str| {
        text.push('\n');
        text.push_str(
            &json!({
                "type": "assistant", "isSidechain": false, "cwd": "/home/you/work/other",
                "timestamp": at,
                "message": { "role": "assistant", "content": [{ "type": "text", "text": said }] },
            })
            .to_string(),
        );
    };
    let mut text = std::fs::read_to_string(&file).expect("the transcript");
    add(
        &mut text,
        "the first new turn mentions quixotry",
        "2026-10-02T09:00:11.000Z",
    );
    std::fs::write(&file, text).expect("the transcript");
    assert_eq!(hits(&mut conn, "quixotry", json!({})).len(), 1);

    let mut text = std::fs::read_to_string(&file).expect("the transcript");
    add(
        &mut text,
        "the second new turn mentions nothing much",
        "2026-10-02T09:00:12.000Z",
    );
    std::fs::write(&file, text).expect("the transcript");

    let found = hits(&mut conn, "quixotry", json!({}));
    assert_eq!(
        found.len(),
        1,
        "the first new turn, counted once: {found:#?}"
    );
    let found = hits(&mut conn, "much", json!({}));
    assert_eq!(found.len(), 1, "the second new turn: {found:#?}");
}

/// A window can be centred on a hit or started where the last one ended, so a long conversation is
/// read in pieces rather than all at once.
#[test]
fn a_chat_is_read_a_window_at_a_time() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let first = conn.text(
        "read_chat",
        json!({ "client": "opencode", "session": "ses_fixture_main", "count": 1 }),
    );
    assert!(first.contains(OPENCODE_SAID), "{first}");
    assert!(!first.contains(OPENCODE_ANSWERED), "{first}");
    assert!(first.contains("ask again with `first: 2`"), "{first}");

    let second = conn.text(
        "read_chat",
        json!({ "client": "opencode", "session": "ses_fixture_main", "first": 2, "count": 2 }),
    );
    assert!(second.contains("State Recv-Q"), "{second}");
    assert!(second.contains(OPENCODE_ANSWERED), "{second}");
}

/// A conversation that is not there is answered with a sentence naming it, not with an empty read
/// that looks like a conversation with nothing in it.
#[test]
fn reading_a_conversation_that_is_not_there_is_refused_by_name() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let reply = conn.tool(
        "read_chat",
        json!({ "client": "claude", "session": "no-such-conversation" }),
    );
    assert_eq!(reply["result"]["isError"], true);
    let said = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("a message");
    assert!(said.contains("no-such-conversation"), "{said}");
}

/// Each client is carried on with in its own words, and every one of these was read from the
/// client's own `--help` rather than guessed at.
#[test]
fn every_client_is_carried_on_with_its_own_command() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    for (client, session, expected) in [
        (
            "opencode",
            "ses_fixture_main",
            "cd -- /home/you/work/app && opencode --session ses_fixture_main",
        ),
        (
            "claude",
            "claude-fixture",
            "cd -- /home/you/work/app && claude --resume claude-fixture",
        ),
        (
            "codex",
            "01a00000-fixture",
            "cd -- /home/you/work/cart && codex resume 01a00000-fixture",
        ),
        (
            "agy",
            "agy-fixture",
            "cd -- /home/you/work/level && agy --conversation agy-fixture",
        ),
    ] {
        let said = conn.text(
            "continue_command",
            json!({ "client": client, "session": session }),
        );
        assert_eq!(said, expected, "{client}");
    }
}

/// A conversation the index has never seen can still be carried on with, by asking its own client
/// where it is. The alternative is a conversation you started a minute ago that cannot be resumed.
#[test]
fn a_conversation_no_walk_has_read_can_still_be_carried_on_with() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    // A conversation written now, which no walk has indexed: the index is emptied and only the
    // store knows about it.
    let deeper = alone
        .stores
        .root
        .join(".claude/projects/-home-you-work-app");
    std::fs::write(
        deeper.join("brand-new-fixture.jsonl"),
        json!({
            "type": "user", "isSidechain": false, "cwd": "/home/you/work/app",
            "timestamp": "2026-10-09T09:00:00.000Z",
            "message": { "role": "user", "content": "a conversation from a minute ago" },
        })
        .to_string(),
    )
    .expect("a transcript");

    let said = conn.text(
        "continue_command",
        json!({ "client": "claude", "session": "brand-new-fixture" }),
    );
    assert_eq!(
        said,
        "cd -- /home/you/work/app && claude --resume brand-new-fixture"
    );
}

// ---- the index keeps what it has read -------------------------------------------------------------

/// An index from before the index kept history for ever lived in the cache directory, at an older
/// schema version. The first start moves it to the data directory, adds the new columns, and keeps
/// every row: here one conversation that only the index still has.
#[test]
fn an_older_index_is_moved_and_kept() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    drop(conn);
    drop(alone);

    let data = scratch().join("home/.local/share/mcp-history/index.sqlite");
    let cache = scratch().join("cache/mcp-history/index.sqlite");
    let alone = spawn(false, || {
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::rename(&data, &cache).unwrap();
        let _ = std::fs::remove_file(format!("{}-wal", data.display()));
        let _ = std::fs::remove_file(format!("{}-shm", data.display()));
        let old = rusqlite::Connection::open(&cache).unwrap();
        old.execute_batch(
            "insert into session (client, id, title, dir, sub, started, updated, turns, stamp, key)
                 values ('claude', 'only-in-the-index', 'Kept', '/home/you/old', 0, 1, 1, 1, '', '');
             insert into turn (text, client, session, ordinal, role, at, sub)
                 values ('the nebulaharbor plan', 'claude', 'only-in-the-index', 0, 'user', 1, 0);
             alter table session drop column gone;
             pragma user_version = 3;",
        )
        .unwrap();
    });
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    assert!(data.is_file(), "the index is in the data directory");
    assert!(
        !cache.exists(),
        "the old index is still in the cache directory"
    );
    let kept = hits(&mut conn, "nebulaharbor", json!({}));
    assert_eq!(kept.len(), 1, "{kept:#?}");
    assert_eq!(kept[0]["files"], "gone", "{kept:#?}");
    assert!(!hits(&mut conn, OPENCODE_SAID, json!({})).is_empty());
}

/// A second read with nothing changed reads nothing again: that is the whole reason the index keeps
/// a change marker, and a walk that re-read every conversation every time would make the daemon
/// useless on a machine with years of history.
#[test]
fn a_second_read_with_nothing_changed_finds_nothing_to_do() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let again = conn.text("refresh", json!({ "wait": 60 }));
    assert!(again.contains("0 conversations read again"), "{again}");
    assert!(again.contains("already current"), "{again}");
}

/// A conversation that changed is read again, and what was added to it is searchable.
#[test]
fn a_conversation_that_changed_is_read_again() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let file = alone
        .stores
        .claude_dir()
        .join("-home-you-work-app/claude-fixture.jsonl");
    let mut text = std::fs::read_to_string(&file).expect("the transcript");
    text.push('\n');
    text.push_str(
        &json!({
            "type": "assistant", "isSidechain": false, "cwd": "/home/you/work/app",
            "timestamp": "2026-10-01T09:05:00.000Z",
            "message": { "role": "assistant", "content": [
                { "type": "text", "text": "the column is called gross_total" }
            ] },
        })
        .to_string(),
    );
    std::fs::write(&file, text).expect("the transcript");

    let again = conn.text("refresh", json!({ "wait": 60 }));
    assert!(again.contains("1 conversations read again"), "{again}");
    let appended = data(&conn.tool("search", json!({ "query": "gross_total" })));
    assert!(!appended["hits"].as_array().unwrap().is_empty());
    assert!(appended["fresh"].is_null(), "{appended:#?}");
    assert!(!hits(&mut conn, CLAUDE_SAID, json!({})).is_empty());

    // A file rewritten from the start falls back from the cursor append to a full replacement.
    std::fs::write(
        &file,
        format!(
            "{}\n",
            json!({
                "type": "user", "isSidechain": false, "cwd": "/home/you/work/app",
                "sessionId": "claude-fixture", "timestamp": "2026-10-01T09:10:00.000Z",
                "message": { "role": "user", "content": "rewritten from scratch with new_ledger_name" },
            })
        ),
    )
    .expect("rewritten transcript");
    let replaced = conn.text("refresh", json!({ "wait": 60 }));
    assert!(
        replaced.contains("1 conversations read again"),
        "{replaced}"
    );
    assert!(!hits(&mut conn, "new_ledger_name", json!({})).is_empty());
    // The rewrite no longer holds what was said before. The index keeps those turns, as a
    // conversation of their own whose files are gone.
    let earlier = hits(&mut conn, "gross_total", json!({}));
    assert_eq!(earlier.len(), 1, "{earlier:#?}");
    assert!(
        earlier[0]["session"]
            .as_str()
            .unwrap()
            .starts_with("claude-fixture@"),
        "{earlier:#?}"
    );
    assert_eq!(earlier[0]["files"], "gone", "{earlier:#?}");
    assert!(
        earlier[0]["title"]
            .as_str()
            .unwrap()
            .ends_with("(earlier turns)"),
        "{earlier:#?}"
    );
}

/// A conversation whose file left its store stays findable and readable from the index, and the
/// answers say that its files are gone. When the file comes back, the conversation is local again.
#[test]
fn a_conversation_whose_file_is_gone_stays_findable() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    assert!(!hits(&mut conn, CLAUDE_SAID, json!({})).is_empty());

    let file = alone
        .stores
        .claude_dir()
        .join("-home-you-work-app/claude-fixture.jsonl");
    let text = std::fs::read(&file).expect("the transcript");
    std::fs::remove_file(&file).expect("removing the transcript");
    let again = conn.text("refresh", json!({ "wait": 60 }));
    assert!(again.contains("1 no longer in their stores"), "{again}");

    let found = hits(&mut conn, CLAUDE_SAID, json!({}));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0]["files"], "gone", "{found:#?}");
    let said = conn.text(
        "read_chat",
        json!({ "client": "claude", "session": "claude-fixture" }),
    );
    assert!(said.contains(CLAUDE_ANSWERED), "{said}");
    assert!(said.contains("no longer in"), "{said}");
    let resume = conn.tool(
        "continue_command",
        json!({ "client": "claude", "session": "claude-fixture" }),
    );
    assert_eq!(resume["result"]["isError"], true, "{resume}");

    std::fs::write(&file, text).expect("the transcript back");
    indexed(&mut conn);
    let found = hits(&mut conn, CLAUDE_SAID, json!({}));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0]["files"].is_null(), "{found:#?}");
}

/// A client pointed at a store that is not there is reported on the card and does not stop the other
/// three from being read. One broken path must not cost somebody the whole history.
#[test]
fn one_client_that_cannot_be_read_does_not_stop_the_others() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    let mut admin = alone.door("admin");
    admin.open();

    // The startup walk has to finish before the path changes, or its summary is the one this test
    // would be reading.
    indexed(&mut conn);
    admin.text(
        "set_client",
        json!({ "client": "codex", "path": alone.stores.root.join("gone/sessions").to_string_lossy() }),
    );
    let said = indexed(&mut conn);
    assert!(said.contains("Codex"), "{said}");

    assert!(!hits(&mut conn, OPENCODE_SAID, json!({})).is_empty());
    assert!(!hits(&mut conn, CODEX_SAID, json!({})).is_empty());

    let card = conn.resource("mcp://status");
    let codex = card["clients"]
        .as_array()
        .expect("clients")
        .iter()
        .find(|one| one["client"] == "codex")
        .expect("codex on the card");
    assert_eq!(codex["there"], "not there");
}

/// The status card is what the page draws, so the figures on it are the ones the daemon is actually
/// working from: four clients, their paths, and what the index holds from each.
#[test]
fn the_status_card_says_what_is_set_up_and_what_is_indexed() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let card = conn.resource("mcp://status");
    assert_eq!(card["clients"].as_array().expect("clients").len(), 4);
    assert_eq!(card["index"]["reading"], false);
    assert!(card["index"]["turns"].as_i64().expect("turns") > 0);
    assert!(card["index"]["by_client"]["agy"]["sessions"] == 1);
    assert!(card["index"]["at"].as_str().expect("a time").contains('+'));
}

/// A name that is not one of the four is answered with the four, because the caller is a model that
/// guessed and can try again.
#[test]
fn a_client_name_that_is_not_one_of_the_four_is_refused_with_the_four() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();

    let reply = conn.tool(
        "search",
        json!({ "query": "anything", "client": "antigravity" }),
    );
    assert_eq!(reply["result"]["isError"], true);
    let said = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("a message");
    for name in ["opencode", "claude", "codex", "agy"] {
        assert!(said.contains(name), "{said}");
    }
}

impl Alone {
    /// Where the status card should say this client's history is.
    fn stores_path(&self, client: &str) -> String {
        let path = match client {
            "opencode" => self.stores.opencode_db(),
            "claude" => self.stores.claude_dir(),
            "codex" => self.stores.codex_dir(),
            _ => self.stores.agy_dir(),
        };
        path.to_string_lossy().into_owned()
    }
}

#[test]
fn grouped_search_counts_every_matching_turn() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    let db = rusqlite::Connection::open(alone.stores.opencode_db()).unwrap();
    for n in 0..220 {
        db.execute(
            "insert into session_message values (?1, 'ses_fixture_main', 'user', ?2, 1, 1, ?3)",
            rusqlite::params![
                format!("extra-{n}"),
                100 + n,
                json!({"text":"unlimitedmatch"}).to_string()
            ],
        )
        .unwrap();
    }
    db.execute("update session_v2 set time_updated = time_updated + 1", [])
        .unwrap();
    indexed(&mut conn);
    let answer = data(&conn.tool("find_chats", json!({"query":"unlimitedmatch"})));
    assert_eq!(answer["matched"], 220);
    assert_eq!(answer["chats"][0]["matches"], 220);
}

#[test]
fn resume_commands_quote_shell_characters() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    let db = rusqlite::Connection::open(alone.stores.opencode_db()).unwrap();
    db.execute(
        "update session_v2 set directory = ?1 where id = 'ses_fixture_main'",
        ["/tmp/a b's $(echo wrong)"],
    )
    .unwrap();
    let command = conn.text(
        "continue_command",
        json!({"client":"opencode", "session":"ses_fixture_main"}),
    );
    assert_eq!(
        command,
        "cd -- '/tmp/a b'\"'\"'s $(echo wrong)' && opencode --session ses_fixture_main"
    );
}

#[test]
fn a_new_continuation_is_read_before_refresh() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    let path = alone
        .stores
        .codex_dir()
        .join("2026/10/03/rollout-2026-10-03T10-00-00-extra.jsonl");
    std::fs::write(path, format!("{}\n{}\n",
        json!({"type":"session_meta","payload":{"id":"01a00000-fixture","cwd":"/tmp/new"}}),
        json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"text":"fresh continuation"}]}}))).unwrap();
    let text = conn.text(
        "read_chat",
        json!({"client":"codex","session":"01a00000-fixture"}),
    );
    assert!(text.contains("fresh continuation"), "{text}");
}

/// Compress a file as Codex does: `x.jsonl` becomes `x.jsonl.zst`, and the plain file goes.
fn compress(plain: &std::path::Path) {
    let text = std::fs::read(plain).expect("the plain file");
    let packed =
        ruzstd::encoding::compress_to_vec(&text[..], ruzstd::encoding::CompressionLevel::Fastest);
    let mut name = plain.as_os_str().to_owned();
    name.push(".zst");
    std::fs::write(PathBuf::from(name), packed).expect("the compressed file");
    std::fs::remove_file(plain).expect("the plain file removed");
}

/// Codex compresses its older conversations. A compressed conversation is searched and read like a
/// plain one, before and after a refresh.
#[test]
fn a_compressed_conversation_is_found_and_read() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    let plain = alone
        .stores
        .codex_dir()
        .join("2026/10/03/rollout-2026-10-03T07-00-00-01a00009-packed.jsonl");
    std::fs::write(&plain, format!("{}\n{}\n",
        json!({"type":"session_meta","payload":{"id":"01a00009-packed","cwd":"/tmp/packed","timestamp":"2026-10-03T07:00:00Z"}}),
        json!({"type":"response_item","timestamp":"2026-10-03T07:00:01Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"where did the squeezed notes go"}]}}))).unwrap();
    compress(&plain);

    let fresh = hits(&mut conn, "squeezed notes", json!({ "client": "codex" }));
    assert_eq!(fresh.len(), 1, "before a refresh: {fresh:?}");
    indexed(&mut conn);
    let found = hits(&mut conn, "squeezed notes", json!({ "client": "codex" }));
    assert_eq!(found.len(), 1, "after a refresh: {found:?}");
    assert_eq!(found[0]["session"], "01a00009-packed");

    let read = conn.text(
        "read_chat",
        json!({ "client": "codex", "session": "01a00009-packed" }),
    );
    assert!(read.contains("where did the squeezed notes go"), "{read}");
}

/// A file that Codex compresses after the index read it holds the same text. The conversation stays
/// in the index, and its turns are not read a second time.
#[test]
fn a_conversation_compressed_after_it_was_indexed_stays_once() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    let before = hits(&mut conn, CODEX_CONTINUED, json!({ "client": "codex" }));
    assert_eq!(before.len(), 1, "{before:?}");

    let day = alone.stores.codex_dir().join("2026/10/03");
    compress(&day.join("rollout-2026-10-03T08-00-00-01a00000-fixture.jsonl"));
    compress(&day.join("rollout-2026-10-03T09-00-00-01a00000-fixture_01a00003-fixture.jsonl"));

    for when in ["before a refresh", "after a refresh"] {
        for said in [CODEX_SAID, CODEX_CONTINUED] {
            let found = hits(&mut conn, said, json!({ "client": "codex" }));
            assert_eq!(found.len(), 1, "{when}, `{said}`: {found:?}");
            assert_eq!(found[0]["session"], "01a00000-fixture", "{when}: {found:?}");
        }
        let after = hits(&mut conn, CODEX_CONTINUED, json!({ "client": "codex" }));
        assert_eq!(after[0]["turn"], before[0]["turn"], "{when}: {after:?}");
        indexed(&mut conn);
    }
}

#[test]
fn invalid_settings_preserve_the_index_and_report_the_problem() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    std::fs::write(scratch().join("config/mcp-history/clients.json"), "{}").unwrap();
    let answer = indexed(&mut conn);
    assert!(answer.contains("clients.json"), "{answer}");
    assert!(!hits(&mut conn, CODEX_SAID, json!({})).is_empty());
    assert!(
        conn.resource("mcp://status")["problem"]
            .as_str()
            .unwrap()
            .contains("clients.json")
    );
}

#[test]
fn plain_assistant_turns_keep_their_role() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    let path = alone
        .stores
        .claude_dir()
        .join("-home-you-work-app/plain.jsonl");
    std::fs::write(
        path,
        format!(
            "{}\n",
            json!({"type":"assistant","message":{"content":"plainassistantturn"}})
        ),
    )
    .unwrap();
    indexed(&mut conn);
    assert_eq!(
        hits(&mut conn, "plainassistantturn", json!({"role":"assistant"})).len(),
        1
    );
    assert!(hits(&mut conn, "plainassistantturn", json!({"role":"user"})).is_empty());
}

#[test]
fn same_size_rewrites_within_a_second_are_indexed() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    let path = alone
        .stores
        .claude_dir()
        .join("-home-you-work-app/precision.jsonl");
    let write = |text: &str, nanos| {
        std::fs::write(
            &path,
            format!("{}\n", json!({"type":"user","message":{"content":text}})),
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, nanos))
            .unwrap();
    };
    write("oldprecision", 100);
    indexed(&mut conn);
    assert_eq!(hits(&mut conn, "oldprecision", json!({})).len(), 1);
    write("newprecision", 200);
    indexed(&mut conn);
    assert_eq!(hits(&mut conn, "newprecision", json!({})).len(), 1);
    // The text the rewrite replaced stays, in a conversation of its own whose files are gone.
    let earlier = hits(&mut conn, "oldprecision", json!({}));
    assert_eq!(earlier.len(), 1, "{earlier:#?}");
    assert_eq!(earlier[0]["files"], "gone", "{earlier:#?}");
}

#[test]
fn refresh_rejects_unbounded_waits_without_panicking() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    for wait in [-1.0, 61.0, 1e100] {
        let reply = conn.tool("refresh", json!({"wait":wait}));
        assert_eq!(reply["result"]["isError"], true, "{reply}");
    }
    assert!(!hits(&mut conn, CODEX_SAID, json!({})).is_empty());
}

#[test]
fn a_deleted_agy_transcript_is_gone_even_if_its_summary_remains() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    assert!(!hits(&mut conn, AGY_SAID, json!({})).is_empty());
    std::fs::remove_file(alone.stores.agy_dir().join("agy-fixture.db")).unwrap();
    indexed(&mut conn);
    let found = hits(&mut conn, AGY_SAID, json!({}));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0]["files"], "gone", "{found:#?}");
}

#[test]
fn only_the_owner_can_read_the_indexed_conversations() {
    use std::os::unix::fs::PermissionsExt;
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    let directory = scratch().join("home/.local/share/mcp-history");
    assert_eq!(
        std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(directory.join("index.sqlite"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn searches_read_latest_source_while_a_refresh_write_is_blocked() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);
    let db =
        rusqlite::Connection::open(scratch().join("home/.local/share/mcp-history/index.sqlite"))
            .unwrap();
    let mode: String = db
        .query_row("pragma journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    db.execute_batch("begin immediate; update session set title='uncommitted sentinel';")
        .unwrap();

    let file = alone
        .stores
        .claude_dir()
        .join("-home-you-work-app/claude-fixture.jsonl");
    let mut text = std::fs::read_to_string(&file).unwrap();
    text.push('\n');
    text.push_str(&json!({
        "type":"assistant", "isSidechain":false, "cwd":"/home/you/work/app",
        "timestamp":"2026-10-01T09:05:00.000Z",
        "message":{"role":"assistant","content":[{"type":"text","text":"freshnessunderwriteblock"}]}
    }).to_string());
    std::fs::write(file, text).unwrap();
    conn.text("refresh", json!({"wait":0}));
    // Let the refresh reach the transaction held by this test.
    std::thread::sleep(std::time::Duration::from_millis(200));
    let start = std::time::Instant::now();
    let found = data(&conn.tool("search", json!({"query":"freshnessunderwriteblock"})));
    let elapsed = start.elapsed();
    db.execute_batch("rollback").unwrap();
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "search waited {elapsed:?}"
    );
    assert_eq!(found["hits"].as_array().unwrap().len(), 1, "{found}");
    assert_ne!(found["hits"][0]["title"], "uncommitted sentinel");
    indexed(&mut conn);
}

// ---- the archive -----------------------------------------------------------------------------------

/// Make every file in the fixture stores look as if nobody touched it for 60 days. The archive never
/// moves a conversation that changed in the last week, and the fixtures were written a moment ago.
fn age(home: &std::path::Path) {
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 24 * 60 * 60);
    let mut dirs = vec![home.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("a directory").flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .and_then(|file| file.set_modified(then))
                    .expect("an old file");
            }
        }
    }
}

/// The archive folder the tests use: a local path, which rclone treats as any other remote. It is
/// outside the home directory, so a restart that rebuilds the stores keeps it.
fn archive_dir(_: &Alone) -> PathBuf {
    scratch().join("archive")
}

fn archive_settings(admin: &mut Conn, alone: &Alone, extra: Value) -> String {
    let mut args = json!({ "destination": archive_dir(alone).to_string_lossy() });
    for (key, value) in extra.as_object().cloned().unwrap_or_default() {
        args[key] = value;
    }
    admin.text("set_archive", args)
}

/// The archive is off until the person turns it on, and the plan says what would move without
/// moving it.
#[test]
fn the_archive_moves_nothing_until_it_is_on() {
    let alone = daemon();
    age(&alone.stores.root);
    let mut conn = alone.connect();
    conn.open();
    let mut admin = alone.door("admin");
    admin.open();
    archive_settings(&mut admin, &alone, json!({}));
    indexed(&mut conn);

    let plan = data(&admin.tool("plan_archive", json!({})));
    let claude = plan["clients"]
        .as_array()
        .expect("clients")
        .iter()
        .find(|client| client["client"] == "claude")
        .expect("claude")
        .clone();
    assert!(claude["due"].as_u64().expect("due") >= 1, "{plan:#}");

    assert!(
        alone
            .stores
            .claude_dir()
            .join("-home-you-work-app/claude-fixture.jsonl")
            .is_file()
    );
    assert!(!archive_dir(&alone).exists());
}

/// A moved conversation leaves its store, the archive holds it, and it is still found and read.
#[test]
fn an_archived_conversation_is_found_and_read_without_its_local_copy() {
    let alone = daemon();
    age(&alone.stores.root);
    let mut conn = alone.connect();
    conn.open();
    let mut admin = alone.door("admin");
    admin.open();
    indexed(&mut conn);
    // Agy keeps a folder per conversation beside `conversations/`, with empty folders in it.
    let brain = alone
        .stores
        .agy_dir()
        .parent()
        .expect("the Agy directory")
        .join("brain/agy-fixture");
    std::fs::create_dir_all(brain.join("scratch")).expect("an empty folder");
    std::fs::create_dir_all(brain.join("logs")).expect("a folder");
    std::fs::write(brain.join("logs/transcript.jsonl"), "{}\n").expect("a file");
    age(&alone.stores.root);
    archive_settings(&mut admin, &alone, json!({ "on": true }));
    indexed(&mut conn);

    assert!(!brain.exists(), "the conversation's folder is still there");
    let local = alone
        .stores
        .claude_dir()
        .join("-home-you-work-app/claude-fixture.jsonl");
    assert!(!local.exists(), "the local copy is still there");
    assert!(
        archive_dir(&alone)
            .join("claude/-home-you-work-app/claude-fixture.jsonl")
            .is_file()
    );
    assert!(
        archive_dir(&alone)
            .join("agy/conversations/agy-fixture.db")
            .is_file()
    );

    let found = hits(&mut conn, CLAUDE_SAID, json!({}));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0]["files"], "archive", "{found:#?}");
    let said = conn.text(
        "read_chat",
        json!({ "client": "claude", "session": "claude-fixture" }),
    );
    assert!(said.contains(CLAUDE_ANSWERED), "{said}");
    assert!(said.contains("in the archive"), "{said}");

    let resume = conn.tool(
        "continue_command",
        json!({ "client": "claude", "session": "claude-fixture" }),
    );
    assert_eq!(resume["result"]["isError"], true, "{resume}");

    // A second walk keeps the archived conversation, although its store no longer has it.
    indexed(&mut conn);
    assert_eq!(hits(&mut conn, CLAUDE_SAID, json!({})).len(), 1);
}

/// A restored conversation is back in its store and can be resumed.
#[test]
fn a_restored_conversation_can_be_resumed() {
    let alone = daemon();
    age(&alone.stores.root);
    let mut conn = alone.connect();
    conn.open();
    let mut admin = alone.door("admin");
    admin.open();
    indexed(&mut conn);
    archive_settings(&mut admin, &alone, json!({ "on": true }));
    indexed(&mut conn);

    let said = admin.text(
        "restore_chat",
        json!({ "client": "codex", "session": "01a00000-fixture" }),
    );
    assert!(said.contains("Restored"), "{said}");
    // The archive is still on, and the restored files carry their old times. The next walk must
    // leave them where they are, so the person can resume the conversation.
    indexed(&mut conn);
    assert!(
        alone
            .stores
            .codex_dir()
            .join("2026/10/03/rollout-2026-10-03T08-00-00-01a00000-fixture.jsonl")
            .is_file()
    );
    let resume = conn.text(
        "continue_command",
        json!({ "client": "codex", "session": "01a00000-fixture" }),
    );
    assert!(resume.contains("01a00000-fixture"), "{resume}");
    assert_eq!(hits(&mut conn, CODEX_SAID, json!({})).len(), 1);
}

/// An index that does not have what the archive holds, such as a new one on another machine, reads
/// it back from the archive, and the answers say where the files are.
#[test]
fn a_new_index_reads_the_archive_back() {
    let alone = spawn(true, || {
        let archive = scratch().join("archive");
        let project = archive.join("claude/-home-you-work-old");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("archived-only.jsonl"),
            format!(
                "{}\n",
                json!({ "type": "user", "cwd": "/home/you/work/old", "sessionId": "archived-only",
                        "timestamp": "2026-08-01T09:00:00.000Z",
                        "message": { "content": "the quasarlantern idea" } })
            ),
        )
        .unwrap();
        let config = scratch().join("config/mcp-history");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("archive.json"),
            json!({ "on": false, "destination": archive.to_string_lossy() }).to_string(),
        )
        .unwrap();
    });
    let mut conn = alone.connect();
    conn.open();
    indexed(&mut conn);

    let found = hits(&mut conn, "quasarlantern", json!({}));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0]["files"], "archive", "{found:#?}");
    let said = conn.text(
        "read_chat",
        json!({ "client": "claude", "session": "archived-only" }),
    );
    assert!(said.contains("quasarlantern"), "{said}");
}

/// OpenCode rows leave through OpenCode's own delete command, and the archive holds them as a small
/// database that the OpenCode reader reads.
#[test]
fn opencode_conversations_leave_through_opencode_itself() {
    let alone = daemon();
    age(&alone.stores.root);
    let mut conn = alone.connect();
    conn.open();
    let mut admin = alone.door("admin");
    admin.open();
    indexed(&mut conn);
    archive_settings(&mut admin, &alone, json!({ "on": true }));
    indexed(&mut conn);

    let calls = std::fs::read_to_string(alone.stores.root.join("opencode-calls"))
        .expect("the stand-in was called");
    assert!(calls.contains("session delete ses_fixture_main"), "{calls}");
    let copy = archive_dir(&alone).join("opencode/ses_fixture_main.db");
    let rows: String = rusqlite::Connection::open(&copy)
        .expect("the archived database")
        .query_row("select title from session_v2", [], |row| row.get(0))
        .expect("the conversation");
    assert_eq!(rows, "Socket tuning");
}

/// Agy writes the zero time, year 1, as the last change of some conversations. That is no time, and
/// the file's own time stands in for it, so the archive does not take a new conversation for an
/// ancient one.
#[test]
fn a_zero_time_from_agy_does_not_make_a_conversation_due() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    let mut admin = alone.door("admin");
    admin.open();
    indexed(&mut conn);
    let summaries = alone
        .stores
        .agy_dir()
        .parent()
        .unwrap()
        .join("conversation_summaries.db");
    rusqlite::Connection::open(&summaries)
        .unwrap()
        .execute(
            "update conversation_summaries set last_modified_time = '0001-01-01 00:00:00+00:00'",
            [],
        )
        .unwrap();
    indexed(&mut conn);
    archive_settings(&mut admin, &alone, json!({}));

    let plan = data(&admin.tool("plan_archive", json!({})));
    let agy = plan["clients"]
        .as_array()
        .expect("clients")
        .iter()
        .find(|client| client["client"] == "agy")
        .expect("agy")
        .clone();
    assert_eq!(agy["due"], 0, "{plan:#}");
}

/// A conversation that changed in the last week stays, whatever the limits say.
#[test]
fn a_recent_conversation_stays_local() {
    let alone = daemon();
    let mut conn = alone.connect();
    conn.open();
    let mut admin = alone.door("admin");
    admin.open();
    indexed(&mut conn);
    archive_settings(
        &mut admin,
        &alone,
        json!({ "on": true, "most_per_client": 0 }),
    );
    indexed(&mut conn);
    assert!(
        alone
            .stores
            .claude_dir()
            .join("-home-you-work-app/claude-fixture.jsonl")
            .is_file()
    );
}

/// Over the size limit, a client's oldest conversations move although they are younger than the
/// age limit.
#[test]
fn a_client_over_its_limit_moves_its_oldest_conversations() {
    let alone = daemon();
    age(&alone.stores.root);
    let mut conn = alone.connect();
    conn.open();
    let mut admin = alone.door("admin");
    admin.open();
    indexed(&mut conn);
    archive_settings(
        &mut admin,
        &alone,
        json!({ "on": true, "older_than_days": 100000, "most_per_client": 0 }),
    );
    indexed(&mut conn);
    assert!(
        archive_dir(&alone)
            .join("claude/-home-you-work-app/claude-fixture.jsonl")
            .is_file()
    );
}
