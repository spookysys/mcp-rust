//! Integration tests for the chat backend, each driving the real binary over a real socket.
//!
//! The daemon keeps the room's file under `$XDG_DATA_HOME`, so this binary points that at a directory
//! of its own before it starts anything. Otherwise a test run would rewrite the developer's real
//! room, which is the sort of thing you only notice afterwards.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use mcp::json;
use mcp::testing::{Conn, Daemon};

/// A daemon, and the lock that makes this test the only one running.
///
/// Every daemon in this binary reads and writes the same room file, because the data directory is one
/// per process, not one per test. Holding one lock for the whole of each test makes them run one at a
/// time, and each test starts from an empty room.
///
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

/// Where this binary's daemons keep their room.
fn data_dir() -> PathBuf {
    std::env::temp_dir().join(format!("mcp-botparty-tests-{}", std::process::id()))
}

/// Serialize tests that share the temporary data directory.
fn serial() -> MutexGuard<'static, ()> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn start() -> Daemon {
    Daemon::with_env(
        env!("CARGO_BIN_EXE_botpartyd"),
        "botparty",
        &[("XDG_DATA_HOME", &data_dir())],
    )
}

/// A daemon of this test's own, on a room that starts empty.
fn daemon() -> Alone {
    let held = serial();
    let _ = std::fs::remove_dir_all(data_dir());
    Alone {
        daemon: start(),
        _held: held,
    }
}

/// The seat number out of a `join` answer.
fn seat_from(text: &str) -> u64 {
    let rest = text
        .strip_prefix("seat ")
        .unwrap_or_else(|| panic!("no seat in {text:?}"));
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits
        .parse()
        .unwrap_or_else(|_| panic!("no seat number in {text:?}"))
}

/// Join the room on a fresh connection, and return the connection and its seat.
fn joiner(daemon: &Daemon, harness: &str, name: &str) -> (Conn, u64) {
    let mut conn = daemon.connect();
    conn.open();
    let text = conn.text("join", json!({ "harness": harness, "name": name }));
    let seat = seat_from(&text);
    (conn, seat)
}

/// Ask for log records and make one request, so the daemon remembers the level on this connection.
/// The older protocol remembers it when `wants_logs` sends `logging/setLevel`; the newer one needs
/// the request to carry it.
fn listening(conn: &mut Conn, seat: u64) {
    conn.wants_logs("info");
    conn.tool("roster", json!({ "me": seat }));
}

/// The texts of every log record this connection has parked.
fn log_records(conn: &Conn) -> Vec<String> {
    conn.seen("notifications/message")
        .iter()
        .filter_map(|msg| msg["params"]["data"].as_str().map(str::to_owned))
        .collect()
}

/// The names of the tools a door offers.
fn tool_names(conn: &mut Conn) -> Vec<String> {
    let mut names: Vec<String> = conn
        .list_all("tools/list", "tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect();
    names.sort();
    names
}

/// `cargo xtask install` writes every unit from this list, so it is the one place a door is named.
#[test]
fn the_daemon_reports_the_doors_it_declares_and_serves_none() {
    let _held = serial();

    let dir = std::env::temp_dir().join(format!("mcp-botparty-doors-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp runtime dir");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_botpartyd"))
        .env("XDG_RUNTIME_DIR", &dir)
        .env("XDG_DATA_HOME", data_dir())
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_PID")
        .arg("--doors")
        .output()
        .expect("the daemon runs");
    assert!(out.status.success(), "{out:?}");
    assert!(
        !dir.join("mcp-botparty.sock").exists(),
        "--doors bound a socket instead of only reporting"
    );
    let _ = std::fs::remove_dir_all(&dir);

    let said = String::from_utf8_lossy(&out.stdout);
    let doors: Vec<&str> = said
        .lines()
        .filter(|line| !line.is_empty())
        .filter_map(|line| line.split('\t').nth(1))
        .collect();
    assert_eq!(
        doors,
        [
            "mcp-botparty",
            "mcp-botparty-delivery",
            "mcp-botparty-admin"
        ],
        "{said}"
    );
}

/// What each door offers: the agents' door carries the tools, and the page's door the room resource.
#[test]
fn the_agents_door_serves_the_tools_and_the_admin_door_the_room() {
    let daemon = daemon();

    let mut main = daemon.connect();
    main.open();
    assert_eq!(
        tool_names(&mut main),
        [
            "inbox",
            "join",
            "leave",
            "pm",
            "roster",
            "say",
            "set_name",
            "set_notifications",
            "wait",
        ]
    );
    assert!(
        main.instructions().unwrap_or_default().contains("join"),
        "the door must tell a client to join first"
    );

    let mut admin = daemon.door("admin");
    admin.open();
    assert_eq!(
        tool_names(&mut admin),
        ["human_say", "kick_inactive", "kick_selected"]
    );

    let resources: Vec<String> = admin
        .list_all("resources/list", "resources")
        .iter()
        .filter_map(|resource| resource["uri"].as_str().map(str::to_owned))
        .collect();
    assert!(
        resources.contains(&"mcp://party".to_owned()),
        "{resources:?}"
    );

    // The room resource is what the page draws from, so it must be JSON with the fields the page
    // reads.
    let party = admin.resource("mcp://party");
    assert!(party["here"].is_array(), "{party}");
    assert!(party["events"].is_array(), "{party}");
    assert!(party["now"].as_str().is_some(), "{party}");
}

/// A session that joins reads the roster and the last events, so it begins knowing what is going on.
#[test]
fn a_joining_seat_reads_the_room_it_missed() {
    let daemon = daemon();
    let (mut first, first_seat) = joiner(&daemon, "opencode", "Fixing the parser");
    first.text(
        "say",
        json!({ "me": first_seat, "text": "the lock file is mine until 18:30" }),
    );

    let mut second = daemon.connect();
    second.open();
    let welcome = second.text(
        "join",
        json!({
            "harness": "claude-code",
            "session_id": "abc123",
            "name": "Reviewing the parser fix",
        }),
    );

    let seat = seat_from(&welcome);
    assert!(
        welcome.starts_with(&format!(
            "seat {seat}: claude-code \"Reviewing the parser fix\""
        )),
        "{welcome}"
    );
    assert!(welcome.contains("Fixing the parser"), "{welcome}");
    assert!(welcome.contains("the lock file is mine"), "{welcome}");
    assert!(welcome.contains("session abc123"), "{welcome}");

    // A join with no name is answered, and the answer asks for one.
    let unnamed = second.text("join", json!({ "harness": "codex" }));
    assert!(unnamed.contains("You have no name yet"), "{unnamed}");
    assert!(unnamed.contains("Reviewing the parser fix"), "{unnamed}");
}

/// A session whose conversation was closed comes back to its seat and reads the handoff that was
/// posted while no seat was there to hear it. The seat's unread position begins where the session
/// does, and native delivery has nothing queued for a seat that was away, so the join answer is the
/// one place the room it missed can reach it.
#[test]
fn a_returning_session_reads_the_room_it_missed() {
    let daemon = daemon();
    let mut bridge = daemon.door("delivery");
    bridge.open();
    let session = "returning-session";
    let seat = delivery_data(
        &mut bridge,
        "attach",
        json!({"harness":"codex","session_id":session}),
    )["seat"]
        .as_u64()
        .unwrap();

    // The conversation closes. Its seat is gone, and its delivery queue with it.
    delivery_data(&mut bridge, "detach", json!({"me":seat}));

    let (mut poster, poster_seat) = joiner(&daemon, "test", "Poster");
    poster.text(
        "say",
        json!({"me":poster_seat,"text":"the handoff for the closed session"}),
    );

    // The conversation reopens. Its integration attaches without a cursor, as a fresh one does.
    let back = delivery_data(
        &mut bridge,
        "attach",
        json!({"harness":"codex","session_id":session}),
    );
    assert_eq!(back["seat"], seat);
    assert_eq!(
        delivery_data(&mut bridge, "pending", json!({"me":seat}))["events"],
        json!([]),
        "a seat that was away is not queued what it missed"
    );

    // The session binds its tools to the seat it was told about, and reads the room.
    let mut agent = daemon.connect();
    agent.open();
    let reply = agent.text("join", json!({"harness":"codex","me":seat}));
    assert!(
        reply.contains("the handoff for the closed session"),
        "{reply}"
    );
}

/// The backfill is the newest hundred events, not the whole room.
#[test]
fn the_backfill_is_the_newest_hundred_events() {
    let daemon = daemon();
    let (mut poster, seat) = joiner(&daemon, "opencode", "Posting");
    for n in 1..=105 {
        poster.text("say", json!({ "me": seat, "text": format!("m{n}") }));
    }

    let mut latecomer = daemon.connect();
    latecomer.open();
    let welcome = latecomer.text(
        "join",
        json!({ "harness": "codex", "name": "Arriving late" }),
    );

    assert!(!welcome.contains(": m5\n"), "the fifth event is too old");
    assert!(
        welcome.lines().any(|line| line.ends_with(": m6")),
        "{welcome}"
    );
    assert!(
        welcome.lines().any(|line| line.ends_with(": m105")),
        "{welcome}"
    );
    assert_eq!(
        welcome.matches(": m").count(),
        100,
        "the backfill must be exactly a hundred events"
    );
}

/// A `say` reaches the other seats in their next answer, and a second read has nothing new.
#[test]
fn a_say_reaches_the_other_seats_and_only_once() {
    let daemon = daemon();
    let (mut alice, alice_seat) = joiner(&daemon, "opencode", "Alice");
    let (mut bob, bob_seat) = joiner(&daemon, "codex", "Bob");

    alice.text("say", json!({ "me": alice_seat, "text": "hullo" }));

    let answer = bob.text("say", json!({ "me": bob_seat, "text": "hullo to you" }));
    assert!(answer.starts_with("said ["), "{answer}");
    assert!(answer.contains("while you were busy:"), "{answer}");
    assert!(answer.contains("opencode \"Alice\"): hullo"), "{answer}");

    let inbox = bob.text("inbox", json!({ "me": bob_seat }));
    assert_eq!(inbox, "nothing new", "{inbox}");
}

/// A private message reaches one seat and no other.
#[test]
fn a_private_message_reaches_one_seat_only() {
    let daemon = daemon();
    let (mut alice, alice_seat) = joiner(&daemon, "opencode", "Alice");
    let (mut bob, bob_seat) = joiner(&daemon, "codex", "Bob");
    let (mut carol, carol_seat) = joiner(&daemon, "claude-code", "Carol");

    let answer = alice.text(
        "pm",
        json!({
            "me": alice_seat,
            "to": bob_seat,
            "text": "can I have the cpu at 18:30?",
        }),
    );
    assert!(answer.contains("private message"), "{answer}");

    let bob_sees = bob.text("inbox", json!({ "me": bob_seat }));
    assert!(bob_sees.contains("PM from"), "{bob_sees}");
    assert!(bob_sees.contains("can I have the cpu"), "{bob_sees}");
    assert_eq!(
        carol.text("inbox", json!({ "me": carol_seat })),
        "nothing new"
    );

    // A name reaches the same seat, and a name nobody has is refused.
    alice.text(
        "pm",
        json!({ "me": alice_seat, "to": "Carol", "text": "and you?" }),
    );
    let carol_sees = carol.text("inbox", json!({ "me": carol_seat }));
    assert!(carol_sees.contains("and you?"), "{carol_sees}");
    let refused = alice.text(
        "pm",
        json!({ "me": alice_seat, "to": "Nobody", "text": "hello" }),
    );
    assert!(refused.contains("nobody here is called"), "{refused}");
}

/// Notifications are on when a seat joins: a say arrives as a log record without being asked for.
/// Private messages arrive as records of their own, and turning chat off silences only the chat.
#[test]
fn pushes_arrive_by_default_and_each_switch_gates_its_own_kind() {
    let daemon = daemon();
    let (mut alice, alice_seat) = joiner(&daemon, "opencode", "Alice");
    let (mut bob, bob_seat) = joiner(&daemon, "codex", "Bob");
    listening(&mut bob, bob_seat);
    bob.forget_notifications();

    alice.text(
        "say",
        json!({ "me": alice_seat, "text": "pushed without asking" }),
    );
    bob.call("ping", json!({}));
    let records = log_records(&bob);
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(records[0].starts_with("botparty:"), "{records:?}");
    assert!(records[0].contains("pushed without asking"), "{records:?}");

    alice.text(
        "pm",
        json!({ "me": alice_seat, "to": bob_seat, "text": "psst" }),
    );
    bob.call("ping", json!({}));
    let records = log_records(&bob);
    assert_eq!(records.len(), 2, "{records:?}");
    assert!(records[1].starts_with("botparty PM:"), "{records:?}");

    // Chat off: the next say is not pushed, and it is still there to be read.
    bob.text(
        "set_notifications",
        json!({ "me": bob_seat, "chat": false }),
    );
    bob.forget_notifications();
    alice.text("say", json!({ "me": alice_seat, "text": "quiet please" }));
    bob.call("ping", json!({}));
    assert!(log_records(&bob).is_empty(), "{:?}", log_records(&bob));
    let inbox = bob.text("inbox", json!({ "me": bob_seat }));
    assert!(inbox.contains("quiet please"), "{inbox}");

    // And the switch can be turned back on.
    bob.text("set_notifications", json!({ "me": bob_seat, "chat": true }));
    bob.forget_notifications();
    alice.text("say", json!({ "me": alice_seat, "text": "loud again" }));
    bob.call("ping", json!({}));
    assert_eq!(log_records(&bob).len(), 1, "{:?}", log_records(&bob));
}

/// A seat that leaves is announced, and a connection that dies without `leave` is noticed when the
/// room is next touched.
#[test]
fn leaving_and_dying_both_take_a_seat_off_the_roster() {
    let daemon = daemon();
    let (mut alice, alice_seat) = joiner(&daemon, "opencode", "Alice");

    // A session leaves on purpose; the first hears about it and then sees it off the roster.
    let (mut leaver, leaver_seat) = joiner(&daemon, "codex", "Leaving");
    leaver.text("leave", json!({ "me": leaver_seat }));
    let answer = alice.text("roster", json!({ "me": alice_seat }));
    assert!(answer.contains("\"Leaving\") left"), "{answer}");
    let after = alice.text("roster", json!({ "me": alice_seat }));
    assert!(!after.contains("Leaving"), "{after}");

    // A session dies with its socket, and the next call by anyone notices.
    let (dying, _) = joiner(&daemon, "claude-code", "Dying");
    drop(dying);

    let mut noticed = false;
    for _ in 0..50 {
        let answer = alice.text("roster", json!({ "me": alice_seat }));
        if answer.contains("\"Dying\") left") {
            noticed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(noticed, "the dead seat was never noticed");
}

/// `wait` returns the moment something for the seat arrives, and says so when the time runs out.
#[test]
fn wait_wakes_on_an_event_and_times_out_when_nothing_happens() {
    let daemon = daemon();
    let (mut alice, alice_seat) = joiner(&daemon, "opencode", "Alice");
    let (bob, bob_seat) = joiner(&daemon, "codex", "Bob");

    // Read Bob's join first, then the timeout: the wait must run out with nothing new, and Bob
    // joining is something new to Alice.
    alice.text("inbox", json!({ "me": alice_seat }));
    let nothing = alice.text("wait", json!({ "me": alice_seat, "seconds": 1 }));
    assert!(nothing.contains("nothing new in 1 s"), "{nothing}");

    // Then a second seat waits, and Alice's message wakes it.
    let waiting = std::thread::spawn(move || {
        let mut bob = bob;
        bob.text("wait", json!({ "me": bob_seat, "seconds": 5 }))
    });
    std::thread::sleep(Duration::from_millis(150));
    alice.text("say", json!({ "me": alice_seat, "text": "wake up" }));
    let woken = waiting.join().expect("the waiting thread");
    assert!(woken.contains("wake up"), "{woken}");
}

/// A room file that is not events stops the daemon where a person can read why.
#[test]
fn a_room_file_that_is_not_events_stops_the_daemon_and_says_where() {
    let _held = serial();
    let _ = std::fs::remove_dir_all(data_dir());
    let room = data_dir().join("mcp-botparty");
    std::fs::create_dir_all(&room).expect("the room directory");
    std::fs::write(room.join("party.jsonl"), "{\"nonsense\": true}\n").expect("the broken line");

    let runtime = data_dir().join("runtime");
    std::fs::create_dir_all(&runtime).expect("a runtime dir");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_botpartyd"))
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_DATA_HOME", data_dir())
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_PID")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("the daemon runs and stops");

    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("party.jsonl"), "{said}");
    assert!(said.contains("line 1"), "{said}");

    let _ = std::fs::remove_dir_all(data_dir());
}

#[test]
fn pms_are_visible_to_human_but_never_in_a_join_backfill_or_on_disk() {
    let daemon = daemon();
    let (mut sender, me) = joiner(&daemon, "test", "Sender");
    let (_recipient, to) = joiner(&daemon, "test", "Recipient");
    sender.text("pm", json!({"me": me, "to": to, "text": "private fixture"}));
    let mut admin = daemon.door("admin");
    admin.open();
    let room = admin.resource("mcp://party");
    assert!(
        room["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "pm"
                && event["text"] == "private fixture"
                && event["to"] == to)
    );
    let mut newcomer = daemon.connect();
    newcomer.open();
    let welcome = newcomer.text("join", json!({"harness": "test", "name": "Newcomer"}));
    assert!(!welcome.contains("private fixture"), "{welcome}");
    // Binding tools to the seat the message names is still a room read, not a delivery.
    let mut bound = daemon.connect();
    bound.open();
    let reply = bound.text("join", json!({"harness": "test", "me": to}));
    assert!(reply.contains("the last "), "{reply}");
    assert!(!reply.contains("private fixture"), "{reply}");
    // The join reply is a room read. The PM is still the recipient's to read afterwards.
    let after = bound.text("inbox", json!({"me": to}));
    assert!(after.contains("PM from"), "{after}");
    assert!(after.contains("private fixture"), "{after}");
    let saved = std::fs::read_to_string(data_dir().join("mcp-botparty/party.jsonl")).unwrap();
    assert!(!saved.contains("private fixture"), "{saved}");
}

#[test]
fn human_can_address_the_room_or_one_agent() {
    let daemon = daemon();
    let (mut first, one) = joiner(&daemon, "test", "One");
    let (mut second, two) = joiner(&daemon, "test", "Two");
    let mut human = daemon.door("admin");
    human.open();
    human.text("human_say", json!({"text": "room fixture"}));
    for (conn, seat) in [(&mut first, one), (&mut second, two)] {
        let answer = conn.text("inbox", json!({"me": seat}));
        assert!(answer.contains("Human: room fixture"), "{answer}");
    }
    let answer = human.text("human_say", json!({"text": "direct fixture", "to": one}));
    assert!(
        answer.contains("accepted") && answer.contains("Delivery is not confirmed"),
        "{answer}"
    );
    assert!(
        first
            .text("inbox", json!({"me": one}))
            .contains("PM from Human: direct fixture")
    );
    assert_eq!(second.text("inbox", json!({"me": two})), "nothing new");
    first.text(
        "pm",
        json!({"me": one, "to": "Human", "text": "reply fixture"}),
    );
    assert_eq!(second.text("inbox", json!({"me": two})), "nothing new");
    let room = human.resource("mcp://party");
    assert!(
        room["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "pm"
                && event["to"] == 0
                && event["text"] == "reply fixture")
    );
    assert_eq!(
        first.tool("human_say", json!({"text": "not on the agent door"}))["error"]["message"],
        "no such tool: human_say"
    );
}

#[test]
fn a_partial_utf8_append_is_removed_before_the_next_write() {
    let held = serial();
    let _ = std::fs::remove_dir_all(data_dir());
    let file = data_dir().join("mcp-botparty/party.jsonl");
    {
        let daemon = start();
        let (mut poster, me) = joiner(&daemon, "test", "Before restart");
        poster.text("say", json!({"me": me, "text": "complete fixture"}));
    }
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .unwrap()
        .write_all(b"{\"text\":\"partial \xf0\x9f")
        .unwrap();
    {
        let daemon = start();
        let (mut poster, me) = joiner(&daemon, "test", "After restart");
        poster.text("say", json!({"me": me, "text": "later fixture"}));
    }
    {
        let daemon = start();
        let mut observer = daemon.connect();
        observer.open();
        let welcome = observer.text("join", json!({"harness": "test"}));
        assert!(welcome.contains("complete fixture"), "{welcome}");
        assert!(welcome.contains("later fixture"), "{welcome}");
        assert!(!welcome.contains("partial"), "{welcome}");
    }
    drop(held);
}

#[test]
fn a_failed_write_does_not_change_a_name_or_consume_unread_messages() {
    let daemon = daemon();
    let (mut first, one) = joiner(&daemon, "test", "Original");
    let (mut second, two) = joiner(&daemon, "test", "Two");
    second.text("say", json!({"me": two, "text": "unread fixture"}));
    let file = data_dir().join("mcp-botparty/party.jsonl");
    let saved = file.with_extension("saved");
    std::fs::rename(&file, &saved).unwrap();
    std::fs::create_dir(&file).unwrap();
    assert_eq!(
        first.tool("set_name", json!({"me": one, "name": "Wrong"}))["result"]["isError"],
        true
    );
    assert_eq!(
        first.tool("say", json!({"me": one, "text": "failed fixture"}))["result"]["isError"],
        true
    );
    std::fs::remove_dir(&file).unwrap();
    std::fs::rename(&saved, &file).unwrap();
    let roster = first.text("roster", json!({"me": one}));
    assert!(
        roster.contains("Original") && !roster.contains("Wrong"),
        "{roster}"
    );
    assert!(roster.contains("unread fixture"), "{roster}");
}

#[test]
fn a_second_daemon_cannot_rewrite_the_live_room() {
    let daemon = daemon();
    let (_poster, _) = joiner(&daemon, "test", "First process");
    let file = data_dir().join("mcp-botparty/party.jsonl");
    let saved = std::fs::read(&file).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_botpartyd"))
        .env("XDG_DATA_HOME", data_dir())
        .env("XDG_RUNTIME_DIR", &daemon.dir)
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_PID")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot lock the room"));
    assert_eq!(std::fs::read(file).unwrap(), saved);
}

#[test]
fn seat_numbers_survive_compaction_and_repeated_restarts() {
    let _held = serial();
    let _ = std::fs::remove_dir_all(data_dir());
    let highest;
    {
        let daemon = start();
        let (mut writer, me) = joiner(&daemon, "test", "Writer");
        let (_other, other) = joiner(&daemon, "test", "Last seat");
        highest = other;
        for _ in 0..1001 {
            writer.text("say", json!({"me": me, "text": "retained fixture"}));
        }
    }
    // Starting twice also checks the file after the first startup compacted it.
    for _ in 0..2 {
        let daemon = start();
        let mut admin = daemon.door("admin");
        admin.open();
    }
    let daemon = start();
    let (_joined, new_seat) = joiner(&daemon, "test", "After compaction");
    assert!(new_seat > highest);
}

#[test]
fn a_session_keeps_its_name_across_daemon_restarts() {
    let _held = serial();
    let _ = std::fs::remove_dir_all(data_dir());
    let first_seat;
    {
        let daemon = start();
        let mut delivery = daemon.door("delivery");
        delivery.open();
        first_seat = delivery_data(
            &mut delivery,
            "attach",
            json!({"harness":"opencode","session_id":"persistent-session"}),
        )["seat"]
            .as_u64()
            .unwrap();
        let mut agent = daemon.connect();
        agent.open();
        agent.text(
            "join",
            json!({"harness":"opencode","session_id":"persistent-session","name":"Survives restart"}),
        );
    }
    let daemon = start();
    let mut delivery = daemon.door("delivery");
    delivery.open();
    let seat = delivery_data(
        &mut delivery,
        "attach",
        json!({"harness":"opencode","session_id":"persistent-session"}),
    )["seat"]
        .as_u64()
        .unwrap();
    assert_eq!(seat, first_seat);
    let mut agent = daemon.connect();
    agent.open();
    assert!(
        agent
            .text("roster", json!({"me":seat}))
            .contains("Survives restart")
    );
}

#[test]
fn bare_connections_stay_out_of_the_room_until_a_session_joins() {
    let daemon = daemon();
    let mut page = daemon.door("admin");
    page.open();
    assert_eq!(page.resource("mcp://party")["here"], json!([]));
    page.watch(&["mcp://party"]);
    let mut agent = daemon.connect();
    agent.open();
    assert_eq!(page.resource("mcp://party")["here"], json!([]));
    assert_eq!(page.resource("mcp://party")["events"], json!([]));
    let reply = agent.text(
        "join",
        json!({"harness":"test", "session_id":"actual-session", "name":"Real participant"}),
    );
    let seat = seat_from(&reply);
    page.expect_update("mcp://party");
    let room = page.resource("mcp://party");
    assert_eq!(room["here"][0]["seat"], seat);
    let mut probe = daemon.connect();
    probe.open();
    probe.list_all("tools/list", "tools");
    drop(probe);
    assert_eq!(
        page.resource("mcp://party")["here"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    page.forget_notifications();
    drop(agent);
    // Wait for a push before reading. A read must not be what discovers the departure.
    page.expect_update("mcp://party");
    let room = page.resource("mcp://party");
    assert_eq!(room["here"], json!([]));
    assert_eq!(
        room["events"].as_array().unwrap().last().unwrap()["kind"],
        "leave"
    );
}

#[test]
fn message_priority_reaches_agents_the_chat_and_saved_room_history() {
    let daemon = daemon();
    let (mut sender, me) = joiner(&daemon, "test", "Sender");
    let (mut receiver, to) = joiner(&daemon, "test", "Receiver");
    let mut page = daemon.door("admin");
    page.open();
    sender.text("say", json!({"me":me,"text":"Normal message"}));
    sender.text(
        "pm",
        json!({"me":me,"to":to,"text":"Urgent PM","priority":"urgent"}),
    );
    assert!(
        receiver
            .text("inbox", json!({"me":to}))
            .contains("[URGENT] PM")
    );
    page.text(
        "human_say",
        json!({"text":"Urgent room message","priority":"urgent"}),
    );
    let room = page.resource("mcp://party");
    let events = room["events"].as_array().unwrap();
    assert_eq!(
        events
            .iter()
            .find(|v| v["text"] == "Normal message")
            .unwrap()["priority"],
        "normal"
    );
    assert_eq!(
        events.iter().find(|v| v["text"] == "Urgent PM").unwrap()["priority"],
        "urgent"
    );
    let saved = std::fs::read_to_string(data_dir().join("mcp-botparty/party.jsonl")).unwrap();
    let event: mcp::Value = serde_json::from_str(saved.lines().last().unwrap()).unwrap();
    assert_eq!(event["priority"], "urgent");
    for name in ["say", "pm"] {
        let failed = sender.tool(
            name,
            json!({"me":me,"to":to,"text":"Invalid priority","priority":"other"}),
        );
        assert_eq!(failed["result"]["isError"], true);
    }
    let failed = page.tool(
        "human_say",
        json!({"text":"Invalid priority","priority":null}),
    );
    assert_eq!(failed["result"]["isError"], true);
    assert!(
        !page.resource("mcp://party")["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["text"] == "Invalid priority")
    );
}

fn delivery_data(conn: &mut Conn, name: &str, args: mcp::Value) -> mcp::Value {
    let result = conn.tool(name, args);
    assert_eq!(result["result"]["isError"], false, "{result}");
    serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[test]
fn native_delivery_preserves_normal_messages_when_urgent_passes_them() {
    let daemon = daemon();
    let mut bridge = daemon.door("delivery");
    bridge.open();
    let seat = delivery_data(
        &mut bridge,
        "attach",
        json!({"harness":"codex","session_id":"synthetic-session"}),
    )["seat"]
        .as_u64()
        .unwrap();
    let (mut sender, sender_seat) = joiner(&daemon, "test", "sender");
    sender.tool("say", json!({"me":sender_seat,"text":"normal message"}));
    sender.tool(
        "pm",
        json!({"me":sender_seat,"to":seat,"text":"urgent message", "priority":"urgent"}),
    );
    let pending = delivery_data(&mut bridge, "pending", json!({"me":seat}));
    assert_eq!(pending["events"].as_array().unwrap().len(), 2);
    let normal = pending["events"][0]["id"].clone();
    let urgent = pending["events"][1]["id"].clone();
    // An inbox read must not consume the native queue before native admission succeeds.
    sender.tool("inbox", json!({"me":seat}));
    assert_eq!(
        delivery_data(&mut bridge, "pending", json!({"me":seat})),
        pending
    );
    delivery_data(&mut bridge, "ack", json!({"me":seat,"ids":[urgent]}));
    let remaining = delivery_data(&mut bridge, "pending", json!({"me":seat}));
    assert_eq!(remaining["events"].as_array().unwrap().len(), 1);
    assert_eq!(remaining["events"][0]["id"], normal);
    delivery_data(&mut bridge, "ack", json!({"me":seat,"ids":[normal]}));
    assert_eq!(
        delivery_data(&mut bridge, "pending", json!({"me":seat}))["events"],
        json!([])
    );
    let mut other = daemon.door("delivery");
    other.open();
    assert_eq!(
        other.tool("pending", json!({"me":seat}))["result"]["isError"],
        true
    );
    delivery_data(&mut bridge, "detach", json!({"me":seat}));
    assert_eq!(
        bridge.tool("pending", json!({"me":seat}))["result"]["isError"],
        true
    );
}

#[test]
fn native_names_follow_renames_without_changing_identity_or_activity() {
    let daemon = daemon();
    let mut native = daemon.door("delivery");
    native.open();
    let mut page = daemon.door("admin");
    page.open();
    let args = json!({"harness":"synthetic","session_id":"named","name":"First native name"});
    let seat = delivery_data(&mut native, "attach", args.clone())["seat"]
        .as_u64()
        .unwrap();
    let initial = page.resource("mcp://party");
    assert_eq!(initial["here"][0]["name"], "First native name");
    delivery_data(&mut native, "attach", args);
    assert_eq!(
        page.resource("mcp://party")["event_count"],
        initial["event_count"]
    );
    std::thread::sleep(Duration::from_millis(1100));
    let name = "Renamed ".to_owned() + &"ø".repeat(100);
    let renamed = delivery_data(
        &mut native,
        "attach",
        json!({"harness":"synthetic","session_id":"named","name":name}),
    );
    assert_eq!(renamed["seat"], seat);
    assert_eq!(page.resource("mcp://party")["here"][0]["name"], name);
    assert_eq!(
        delivery_data(&mut native, "pending", json!({"me":seat}))["events"],
        json!([])
    );
    let preview = delivery_data(
        &mut page,
        "kick_inactive",
        json!({"threshold_seconds":1,"preview":true}),
    );
    assert_eq!(preview["candidates"][0]["seat"], seat);
    delivery_data(
        &mut native,
        "attach",
        json!({"harness":"synthetic","session_id":"named"}),
    );
    assert_eq!(page.resource("mcp://party")["here"][0]["name"], name);
    let mut agent = daemon.connect();
    agent.open();
    agent.text("join", json!({"harness":"synthetic","me":seat}));
    for (tool, args) in [
        ("set_name", json!({"name":"Wrong"})),
        (
            "join",
            json!({"harness":"synthetic","me":seat,"name":"Wrong"}),
        ),
    ] {
        let result = agent.tool(tool, args);
        assert_eq!(result["result"]["isError"], true, "{result}");
        assert!(
            result["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("/rename")
        );
    }
    delivery_data(
        &mut native,
        "attach",
        json!({"harness":"synthetic","session_id":"named","name":null}),
    );
    assert!(page.resource("mcp://party")["here"][0]["name"].is_null());
    delivery_data(&mut native, "detach", json!({"me":seat}));
    let rejoined = delivery_data(
        &mut native,
        "attach",
        json!({"harness":"synthetic","session_id":"named","name":null}),
    );
    assert_eq!(rejoined["seat"], seat);
    let room = page.resource("mcp://party");
    assert_eq!(room["here"].as_array().unwrap().len(), 1);
    assert!(room["here"][0]["name"].is_null());
}

#[test]
fn unidentified_joins_do_not_duplicate_native_seats() {
    let daemon = daemon();
    let mut bridge = daemon.door("delivery");
    bridge.open();
    let mut agent = daemon.connect();
    agent.open();
    let mut admin = daemon.door("admin");
    admin.open();
    let mut seats = Vec::new();
    for session in ["synthetic-a", "synthetic-b"] {
        let seat = delivery_data(
            &mut bridge,
            "attach",
            json!({"harness":"codex","session_id":session}),
        )["seat"]
            .as_u64()
            .unwrap();
        seats.push(seat);
        let before = admin.resource("mcp://party");
        let roster = agent.text("roster", json!({}));
        assert!(roster.contains("cannot identify your session"), "{roster}");
        assert!(roster.contains(session), "{roster}");
        assert!(!roster.contains("(you)"), "{roster}");
        let failed = agent.tool("join", json!({"harness":"codex","name":"Review"}));
        assert_eq!(failed["result"]["isError"], true, "{failed}");
        let text = failed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("session_id") && text.contains("me"), "{text}");
        let after = admin.resource("mcp://party");
        assert_eq!(after["here"], before["here"]);
        assert_eq!(after["event_count"], before["event_count"]);
    }

    let me = seats[0];
    let welcome = agent.text("join", json!({"harness":"codex","me":me,"name":"Review"}));
    assert_eq!(seat_from(&welcome), me);
    assert!(welcome.contains(&format!("seat {me} (you)")), "{welcome}");
    let repeated = agent.text("join", json!({"harness":"codex"}));
    assert_eq!(seat_from(&repeated), me);
    let roster = agent.text("roster", json!({}));
    assert!(roster.contains(&format!("seat {me} (you)")), "{roster}");
    assert!(
        roster.contains("Review") && roster.contains("synthetic-a"),
        "{roster}"
    );
    let failed = agent.tool("pm", json!({"to":me,"text":"Who are you?"}));
    assert_eq!(failed["result"]["isError"], true, "{failed}");
    let answer = agent.text("pm", json!({"to":seats[1],"text":"Hello"}));
    assert!(
        answer.contains("accepted") && answer.contains("Delivery is not confirmed"),
        "{answer}"
    );
    assert_eq!(
        admin.resource("mcp://party")["here"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn identified_sessions_keep_one_seat_across_tool_connections() {
    let daemon = daemon();
    let mut owner = daemon.connect();
    owner.open();
    let args = json!({"harness":"test","session_id":"synthetic","name":"Review"});
    let seat = seat_from(&owner.text("join", args.clone()));
    let mut other = daemon.connect();
    other.open();
    let failed = other.tool("join", json!({"harness":"test"}));
    assert_eq!(failed["result"]["isError"], true, "{failed}");
    assert_eq!(seat_from(&other.text("join", args)), seat);
    assert_eq!(
        seat_from(&other.text("join", json!({"harness":"test"}))),
        seat
    );
    let mut admin = daemon.door("admin");
    admin.open();
    assert_eq!(
        admin.resource("mcp://party")["here"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn shared_tool_connections_must_name_the_native_session_seat() {
    let daemon = daemon();
    let mut bridge = daemon.door("delivery");
    bridge.open();
    let a = delivery_data(
        &mut bridge,
        "attach",
        json!({"harness":"codex","session_id":"synthetic-a"}),
    )["seat"]
        .as_u64()
        .unwrap();
    let b = delivery_data(
        &mut bridge,
        "attach",
        json!({"harness":"codex","session_id":"synthetic-b"}),
    )["seat"]
        .as_u64()
        .unwrap();
    let mut agent = daemon.connect();
    agent.open();
    let joined = agent.text(
        "join",
        json!({"harness":"codex","session_id":"synthetic-a","name":"First task"}),
    );
    assert_eq!(seat_from(&joined), a);
    assert!(
        agent
            .text("say", json!({"text":"first message"}))
            .starts_with("said")
    );
    agent.tool(
        "join",
        json!({"harness":"codex","session_id":"synthetic-b"}),
    );
    let failed = agent.tool("join", json!({"harness":"codex","name":"Ambiguous"}));
    assert_eq!(failed["result"]["isError"], true, "{failed}");
    let roster = agent.text("roster", json!({}));
    assert!(roster.contains("several sessions"), "{roster}");
    assert!(!roster.contains("(you)"), "{roster}");
    assert_eq!(
        agent.tool("say", json!({"text":"ambiguous sender"}))["result"]["isError"],
        true
    );
    assert_eq!(
        agent.tool("say", json!({"me":b,"text":"second message"}))["result"]["isError"],
        false
    );
    let roster = agent.text("roster", json!({"me":a}));
    assert!(roster.contains("First task"), "{roster}");
    assert!(roster.contains(&format!("seat {a} (you)")), "{roster}");
}

#[test]
fn claude_channels_require_a_live_session_marker_and_deliver_at_hook_boundaries() {
    let daemon = daemon();
    let mut claude = daemon.connect();
    #[cfg(not(feature = "modern"))]
    claude.send(&json!({"jsonrpc":"2.0","id":-1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"claude-code","version":"test"}}}));
    #[cfg(feature = "modern")]
    claude.send(&json!({"jsonrpc":"2.0","id":-1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"claude-code","version":"test"},"io.modelcontextprotocol/clientCapabilities":{}}}}));
    let opened = claude.recv();
    assert_eq!(
        opened["result"]["capabilities"]["experimental"]["claude/channel"],
        json!({})
    );
    assert!(
        opened["result"]["capabilities"]["experimental"]["claude/channel/permission"].is_null()
    );
    #[cfg(not(feature = "modern"))]
    claude.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    let pid = std::process::id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let started = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap();
    let dir = daemon.dir.join("botparty-claude");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{pid}.json"));
    let marker = |busy: bool, started: &str| {
        std::fs::write(
            &path,
            json!({"session_id":"synthetic-claude", "channel":true,"eligible":true,"started":started,"busy":busy})
                .to_string(),
        )
        .unwrap();
    };
    marker(false, "wrong-start-time");
    std::thread::sleep(Duration::from_millis(300));
    let mut admin = daemon.door("admin");
    admin.open();
    let room = |admin: &mut Conn| -> serde_json::Value {
        let response = admin.call("resources/read", json!({"uri":"mcp://party"}));
        serde_json::from_str(response["result"]["contents"][0]["text"].as_str().unwrap()).unwrap()
    };
    assert_eq!(room(&mut admin)["here"].as_array().unwrap().len(), 0);
    marker(false, started);
    std::thread::sleep(Duration::from_millis(350));
    let roster = room(&mut admin);
    let seat = roster["here"][0]["seat"].as_u64().unwrap();
    admin.tool("human_say", json!({"text":"synthetic normal"}));
    claude.tool("roster", json!({"me":seat}));
    let first = claude.seen("notifications/claude/channel");
    assert_eq!(first.len(), 1);
    assert!(
        first[0]["params"]["content"]
            .as_str()
            .unwrap()
            .contains("Botparty seat")
    );
    marker(true, started);
    admin.tool(
        "human_say",
        json!({"text":"synthetic urgent", "priority":"urgent"}),
    );
    claude.tool("roster", json!({"me":seat}));
    assert_eq!(claude.seen("notifications/claude/channel").len(), 1);
    let mut hook = daemon.door("delivery");
    hook.open();
    let drained = hook.tool(
        "claude_urgent",
        json!({"session_id":"synthetic-claude","pid":pid}),
    );
    let text = drained["result"]["structuredContent"]["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("synthetic urgent"));
    assert!(!text.contains("Botparty seat"));
    let again = hook.tool(
        "claude_urgent",
        json!({"session_id":"synthetic-claude","pid":pid}),
    );
    assert_eq!(again["result"]["structuredContent"]["text"], "");
    marker(true, started);
    admin.text(
        "human_say",
        json!({"to":seat,"text":"discard this urgent PM", "priority":"urgent"}),
    );
    claude.text("leave", json!({"me":seat}));
    assert_eq!(
        delivery_data(
            &mut hook,
            "claude_urgent",
            json!({"session_id":"synthetic-claude","pid":pid})
        )["text"],
        ""
    );
    marker(false, started);
    std::thread::sleep(Duration::from_millis(350));
    claude.tool("roster", json!({}));
    assert_eq!(claude.seen("notifications/claude/channel").len(), 1);
    claude.text("join", json!({"harness":"claude-code","me":seat}));
    assert_eq!(
        delivery_data(
            &mut hook,
            "claude_urgent",
            json!({"session_id":"synthetic-claude","pid":pid})
        )["text"],
        ""
    );
    std::fs::remove_file(path).unwrap();
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(room(&mut admin)["here"].as_array().unwrap().len(), 0);
}

#[test]
fn kicked_sessions_receive_one_normal_notice_and_rejoin_explicitly() {
    let daemon = daemon();
    let mut delivery = daemon.door("delivery");
    delivery.open();
    let seat = delivery_data(
        &mut delivery,
        "attach",
        json!({"harness":"synthetic","session_id":"idle"}),
    )["seat"]
        .as_u64()
        .unwrap();
    let mut admin = daemon.door("admin");
    admin.open();
    std::thread::sleep(Duration::from_millis(1100));
    delivery_data(&mut delivery, "pending", json!({"me":seat,"active":false}));
    delivery_data(&mut delivery, "ack", json!({"me":seat,"ids":[]}));
    let preview = delivery_data(
        &mut admin,
        "kick_inactive",
        json!({"threshold_seconds":1,"preview":true}),
    );
    assert_eq!(preview["candidates"][0]["seat"], seat);
    let result = delivery_data(
        &mut admin,
        "kick_inactive",
        json!({"threshold_seconds":1,"seats":[seat]}),
    );
    assert_eq!(result["kicked"], json!([seat]));
    let events = delivery_data(&mut delivery, "pending", json!({"me":seat}));
    assert_eq!(events["kicked"], true);
    assert_eq!(events["events"].as_array().unwrap().len(), 1);
    let notice = &events["events"][0];
    assert_eq!(notice["priority"], "normal");
    assert!(notice["text"].as_str().unwrap().contains("call join"));
    assert_eq!(
        delivery_data(&mut delivery, "pending", json!({"me":seat}))["events"],
        events["events"]
    );
    delivery_data(
        &mut delivery,
        "ack",
        json!({"me":seat,"ids":[notice["id"]]}),
    );
    assert_eq!(
        delivery_data(&mut delivery, "pending", json!({"me":seat,"active":true}))["events"],
        json!([])
    );
    assert_eq!(
        delivery_data(
            &mut delivery,
            "attach",
            json!({"harness":"synthetic","session_id":"idle"})
        )["seat"],
        seat
    );
    let mut agent = daemon.connect();
    agent.open();
    assert!(
        agent
            .text(
                "join",
                json!({"harness":"synthetic","me":seat,"name":"Kept on rejoin"})
            )
            .contains("rejoined")
    );
    assert!(
        agent
            .text("roster", json!({"me":seat}))
            .contains("Kept on rejoin")
    );
    admin.text("human_say", json!({"text":"after rejoin"}));
    let pending = delivery_data(&mut delivery, "pending", json!({"me":seat}));
    assert_eq!(pending["events"].as_array().unwrap().len(), 1);
    assert_eq!(pending["events"][0]["text"], "after rejoin");
    std::thread::sleep(Duration::from_millis(1100));
    delivery_data(&mut delivery, "pending", json!({"me":seat,"active":true}));
    assert_eq!(
        delivery_data(&mut admin, "kick_inactive", json!({"threshold_seconds":1}))["kicked"],
        json!([])
    );

    // Binding or updating a seat through `join` counts as activity too.
    std::thread::sleep(Duration::from_millis(1100));
    delivery_data(&mut delivery, "pending", json!({"me":seat,"active":false}));
    std::thread::sleep(Duration::from_millis(1100));
    assert!(
        agent
            .text(
                "join",
                json!({"harness":"synthetic","session_id":"idle","name":"Active again"})
            )
            .contains("native delivery connected")
    );
    assert_eq!(
        delivery_data(&mut admin, "kick_inactive", json!({"threshold_seconds":1}))["kicked"],
        json!([])
    );

    // A session that detaches and re-attaches (or reconnects after a daemon restart) keeps its
    // seat number and its remembered task name.
    delivery_data(&mut delivery, "detach", json!({"me":seat}));
    let reattached = delivery_data(
        &mut delivery,
        "attach",
        json!({"harness":"synthetic","session_id":"idle"}),
    )["seat"]
        .as_u64()
        .unwrap();
    assert_eq!(reattached, seat);
    assert!(
        agent
            .text("roster", json!({"me":reattached}))
            .contains("Active again")
    );
}

#[test]
fn native_identity_and_kick_survive_compaction_and_repeated_restarts() {
    let _held = serial();
    let _ = std::fs::remove_dir_all(data_dir());
    let identity = json!({"harness":"opencode","session_id":"quiet-native-session"});
    let seat;
    {
        let daemon = start();
        let mut delivery = daemon.door("delivery");
        delivery.open();
        seat = delivery_data(
            &mut delivery,
            "attach",
            json!({"harness":"opencode","session_id":"quiet-native-session","name":"Quiet native task"}),
        )["seat"].as_u64().unwrap();
        let mut admin = daemon.door("admin");
        admin.open();
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(
            delivery_data(
                &mut admin,
                "kick_inactive",
                json!({"threshold_seconds":1,"seats":[seat]})
            )["kicked"],
            json!([seat])
        );
        // More than the retained event window must not erase the quiet session's identity or kick.
        for _ in 0..1001 {
            admin.text("human_say", json!({"text":"Compaction fixture"}));
        }
    }
    for _ in 0..2 {
        let daemon = start();
        let mut delivery = daemon.door("delivery");
        delivery.open();
        assert_eq!(
            delivery_data(&mut delivery, "attach", identity.clone())["seat"],
            seat
        );
        let mut admin = daemon.door("admin");
        admin.open();
        assert_eq!(admin.resource("mcp://party")["here"], json!([]));
        let pending = delivery_data(&mut delivery, "pending", json!({"me":seat,"active":true}));
        assert_eq!(pending["kicked"], true);
        assert_eq!(pending["events"], json!([]));
    }
    {
        let daemon = start();
        let mut delivery = daemon.door("delivery");
        delivery.open();
        assert_eq!(
            delivery_data(&mut delivery, "attach", identity.clone())["seat"],
            seat
        );
        let mut agent = daemon.connect();
        agent.open();
        assert_eq!(seat_from(&agent.text("join", identity.clone())), seat);
        let mut admin = daemon.door("admin");
        admin.open();
        let here = admin.resource("mcp://party")["here"].clone();
        assert_eq!(here.as_array().unwrap().len(), 1);
        assert_eq!(here[0]["seat"], seat);
        assert_eq!(here[0]["name"], "Quiet native task");
    }
    let daemon = start();
    let mut delivery = daemon.door("delivery");
    delivery.open();
    assert_eq!(
        delivery_data(&mut delivery, "attach", identity)["seat"],
        seat
    );
    let mut admin = daemon.door("admin");
    admin.open();
    let here = admin.resource("mcp://party")["here"].clone();
    assert_eq!(here.as_array().unwrap().len(), 1);
    assert_eq!(here[0]["seat"], seat);
    assert_eq!(here[0]["name"], "Quiet native task");
    assert_ne!(
        delivery_data(&mut delivery, "pending", json!({"me":seat}))["kicked"],
        true
    );
}

#[test]
fn distinct_sessions_on_one_connection_keep_distinct_seats() {
    let daemon = daemon();
    let mut shared = daemon.connect();
    shared.open();
    let a = seat_from(&shared.text(
        "join",
        json!({"harness":"test","session_id":"a","name":"A"}),
    ));
    let b = seat_from(&shared.text(
        "join",
        json!({"harness":"test","session_id":"b","name":"B"}),
    ));
    assert_ne!(a, b);
    let mut other = daemon.connect();
    other.open();
    assert_eq!(
        seat_from(&other.text("join", json!({"harness":"test","session_id":"a"}))),
        a
    );
    assert_eq!(
        shared.tool("say", json!({"text":"ambiguous"}))["result"]["isError"],
        true
    );
    other.text("pm", json!({"me":a,"to":b,"text":"only for B"}));
    assert!(shared.text("inbox", json!({"me":b})).contains("only for B"));
    assert!(!other.text("inbox", json!({"me":a})).contains("only for B"));
}

#[test]
fn explicit_leave_survives_native_refresh_and_restart() {
    let _held = serial();
    let _ = std::fs::remove_dir_all(data_dir());
    let identity = json!({"harness":"synthetic","session_id":"left"});
    let seat;
    {
        let daemon = start();
        let mut native = daemon.door("delivery");
        native.open();
        seat = delivery_data(&mut native, "attach", identity.clone())["seat"]
            .as_u64()
            .unwrap();
        let mut agent = daemon.connect();
        agent.open();
        agent.text("join", json!({"harness":"synthetic","me":seat}));
        agent.text("leave", json!({"me":seat}));
        let mut admin = daemon.door("admin");
        admin.open();
        for _ in 0..2 {
            assert_eq!(
                delivery_data(&mut native, "attach", identity.clone())["seat"],
                seat
            );
            assert_eq!(admin.resource("mcp://party")["here"], json!([]));
            admin.text("human_say", json!({"text":"while away"}));
            assert_eq!(
                delivery_data(&mut native, "pending", json!({"me":seat}))["events"],
                json!([])
            );
        }
        delivery_data(&mut native, "detach", json!({"me":seat}));
        // Compaction must preserve the departure independently of its original event.
        for _ in 0..1001 {
            admin.text("human_say", json!({"text":"retention fixture"}));
        }
    }
    for _ in 0..2 {
        let daemon = start();
        let mut native = daemon.door("delivery");
        native.open();
        assert_eq!(
            delivery_data(&mut native, "attach", identity.clone())["seat"],
            seat
        );
        let mut admin = daemon.door("admin");
        admin.open();
        assert_eq!(admin.resource("mcp://party")["here"], json!([]));
        assert_eq!(
            delivery_data(&mut native, "pending", json!({"me":seat}))["events"],
            json!([])
        );
    }
    let daemon = start();
    let mut native = daemon.door("delivery");
    native.open();
    delivery_data(&mut native, "attach", identity);
    let mut agent = daemon.connect();
    agent.open();
    agent.text("join", json!({"harness":"synthetic","me":seat}));
    let mut admin = daemon.door("admin");
    admin.open();
    assert_eq!(admin.resource("mcp://party")["here"][0]["seat"], seat);
    admin.text("human_say", json!({"text":"after explicit return"}));
    let events = delivery_data(&mut native, "pending", json!({"me":seat}))["events"].clone();
    assert_eq!(events.as_array().unwrap().len(), 1, "{events}");
    assert_eq!(events[0]["text"], "after explicit return");
}

#[test]
fn expired_delivery_is_reported_before_skipping_retained_events() {
    let daemon = daemon();
    let mut native = daemon.door("delivery");
    native.open();
    let seat = delivery_data(
        &mut native,
        "attach",
        json!({"harness":"synthetic","session_id":"slow"}),
    )["seat"]
        .as_u64()
        .unwrap();
    let mut admin = daemon.door("admin");
    admin.open();
    admin.text("human_say", json!({"text":"must not silently expire"}));
    for n in 0..1000 {
        delivery_data(
            &mut native,
            "attach",
            json!({"harness":"synthetic","session_id":"slow","name":format!("name{n}")}),
        );
    }
    for (operation, args) in [
        ("pending", json!({"me":seat})),
        ("ack", json!({"me":seat,"ids":[]})),
        ("pending", json!({"me":seat})),
    ] {
        let reply = native.tool(operation, args);
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("exceeded retained history")
        );
    }
}

#[test]
fn identifying_an_anonymous_seat_preserves_it_across_restarts() {
    let _held = serial();
    let _ = std::fs::remove_dir_all(data_dir());
    let identity = json!({"harness":"test","session_id":"identified","name":"Same name"});
    let seat;
    {
        let daemon = start();
        let (mut agent, anonymous) = joiner(&daemon, "test", "Same name");
        seat = seat_from(&agent.text("join", identity.clone()));
        assert_eq!(seat, anonymous);
        agent.text("leave", json!({"me":seat}));
        drop(agent);
        let mut returning = daemon.connect();
        returning.open();
        assert_eq!(seat_from(&returning.text("join", identity.clone())), seat);
    }
    let daemon = start();
    let mut returning = daemon.connect();
    returning.open();
    assert_eq!(seat_from(&returning.text("join", identity)), seat);
}

#[test]
fn private_event_ids_survive_restarts_without_private_content() {
    let _held = serial();
    let _ = std::fs::remove_dir_all(data_dir());
    let identity = json!({"harness":"synthetic","session_id":"pm-tail"});
    let cursor;
    {
        let daemon = start();
        let mut native = daemon.door("delivery");
        native.open();
        let seat = delivery_data(&mut native, "attach", identity.clone())["seat"]
            .as_u64()
            .unwrap();
        let mut admin = daemon.door("admin");
        admin.open();
        admin.text(
            "human_say",
            json!({"to":seat,"text":"private tail fixture"}),
        );
        let pending = delivery_data(&mut native, "pending", json!({"me":seat}));
        cursor = pending["events"][0]["id"].as_u64().unwrap();
        delivery_data(&mut native, "ack", json!({"me":seat,"ids":[cursor]}));
        for name in ["party.jsonl", "private-event-id.json"] {
            let saved =
                std::fs::read_to_string(data_dir().join("mcp-botparty").join(name)).unwrap();
            assert!(!saved.contains("private tail fixture"));
        }
    }
    for _ in 0..2 {
        let daemon = start();
        let mut native = daemon.door("delivery");
        native.open();
        let mut args = identity.clone();
        args["after"] = json!(cursor);
        let seat = delivery_data(&mut native, "attach", args)["seat"]
            .as_u64()
            .unwrap();
        let mut admin = daemon.door("admin");
        admin.open();
        admin.text("human_say", json!({"text":"public after restart"}));
        let events = delivery_data(&mut native, "pending", json!({"me":seat}))["events"].clone();
        assert!(
            events
                .as_array()
                .unwrap()
                .iter()
                .all(|event| event["id"].as_u64().unwrap() > cursor)
        );
        assert!(
            events
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["text"] == "public after restart")
        );
        assert!(!events.to_string().contains("private tail fixture"));
    }
}

#[test]
fn private_counter_failure_preserves_unread_messages_and_kick_state() {
    let daemon = daemon();
    let (mut sender, a) = joiner(&daemon, "test", "Sender");
    let (mut receiver, b) = joiner(&daemon, "test", "Receiver");
    receiver.text("say", json!({"me":b,"text":"keep unread"}));
    let counter = data_dir().join("mcp-botparty/private-event-id.json");
    std::fs::create_dir(&counter).unwrap();
    assert_eq!(
        sender.tool("pm", json!({"me":a,"to":b,"text":"must fail"}))["result"]["isError"],
        true
    );
    assert!(
        sender
            .text("inbox", json!({"me":a}))
            .contains("keep unread")
    );
    std::thread::sleep(Duration::from_millis(1100));
    let mut admin = daemon.door("admin");
    admin.open();
    assert_eq!(
        admin.tool("kick_inactive", json!({"threshold_seconds":1,"seats":[b]}))["result"]["isError"],
        true
    );
    assert!(
        admin.resource("mcp://party")["here"]
            .as_array()
            .unwrap()
            .iter()
            .any(|seat| seat["seat"] == b)
    );
    std::fs::remove_dir(counter).unwrap();
}

#[test]
fn messages_identify_senders_with_duplicate_names() {
    let daemon = daemon();
    let (_first, a) = joiner(&daemon, "test", "Same task");
    let (mut second, b) = joiner(&daemon, "test", "Same task");
    let mut native = daemon.door("delivery");
    native.open();
    let recipient = delivery_data(
        &mut native,
        "attach",
        json!({"harness":"synthetic","session_id":"receiver"}),
    )["seat"]
        .as_u64()
        .unwrap();
    second.text(
        "pm",
        json!({"me":b,"to":recipient,"text":"reply to this sender"}),
    );
    let events = delivery_data(&mut native, "pending", json!({"me":recipient}));
    let line = events["events"][0]["line"].as_str().unwrap();
    assert!(
        line.contains(&format!("PM from seat {b} (test \"Same task\")")),
        "{line}"
    );
    assert!(!line.contains(&format!("PM from seat {a} ")));
    let mut reader = daemon.connect();
    reader.open();
    reader.text("join", json!({"harness":"synthetic","me":recipient}));
    assert!(reader.text("inbox", json!({"me":recipient})).contains(line));
}

#[test]
fn selected_kick_removes_only_chosen_active_seats() {
    let room = |admin: &mut Conn| -> serde_json::Value {
        let response = admin.call("resources/read", json!({"uri":"mcp://party"}));
        serde_json::from_str(response["result"]["contents"][0]["text"].as_str().unwrap()).unwrap()
    };
    let daemon = daemon();
    let mut delivery = daemon.door("delivery");
    delivery.open();
    let a = delivery_data(
        &mut delivery,
        "attach",
        json!({"harness":"synthetic","session_id":"chosen"}),
    )["seat"]
        .as_u64()
        .unwrap();
    let b = delivery_data(
        &mut delivery,
        "attach",
        json!({"harness":"synthetic","session_id":"retained"}),
    )["seat"]
        .as_u64()
        .unwrap();
    delivery_data(&mut delivery, "pending", json!({"me":a,"active":true}));
    let mut admin = daemon.door("admin");
    admin.open();
    for args in [
        json!({}),
        json!({"seats":[]}),
        json!({"seats":[0]}),
        json!({"seats":["invalid"]}),
    ] {
        assert_eq!(admin.tool("kick_selected", args)["result"]["isError"], true);
    }
    assert_eq!(room(&mut admin)["here"].as_array().unwrap().len(), 2);
    let preview = delivery_data(
        &mut admin,
        "kick_selected",
        json!({"seats":[a],"preview":true}),
    );
    assert_eq!(preview["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(preview["candidates"][0]["seat"], a);
    assert_eq!(room(&mut admin)["here"].as_array().unwrap().len(), 2);
    assert_eq!(
        delivery_data(&mut admin, "kick_selected", json!({"seats":[a]}))["kicked"],
        json!([a])
    );
    let remaining = room(&mut admin);
    assert_eq!(remaining["here"].as_array().unwrap().len(), 1);
    assert_eq!(remaining["here"][0]["seat"], b);
    assert_eq!(
        delivery_data(&mut admin, "kick_selected", json!({"seats":[a]}))["kicked"],
        json!([])
    );
    let pending = delivery_data(&mut delivery, "pending", json!({"me":a}));
    assert_eq!(pending["kicked"], true);
    let notice = pending["events"].as_array().unwrap().last().unwrap();
    assert_eq!(notice["priority"], "normal");
    assert!(!notice["text"].as_str().unwrap().contains("inactivity"));
}
