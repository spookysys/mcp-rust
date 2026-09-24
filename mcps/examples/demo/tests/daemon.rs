//! Integration tests for the demo backend, each driving the real binary over a real socket.
//!
//! No test names a protocol version. The suite runs once per build, and passing both ways is the proof
//! that a backend's source is the same whichever protocol carries it.

use mcp::json;
use mcp::testing::Daemon;

const NOTES: &str = "mcp://notes";

fn daemon() -> Daemon {
    Daemon::start(env!("CARGO_BIN_EXE_demod"), "demo")
}

/// A connected client with one note already written, which most tests want.
fn with_a_note(d: &Daemon) -> mcp::testing::Conn {
    let mut c = d.connect();
    c.open();
    c.text("write", json!({ "text": "buy milk" }));
    c
}

/// `cargo xtask install` writes every unit from this list, so it is the one place a door is named.
///
/// The daemon prints its doors and exits, binding nothing. Each line is the descriptor name its unit
/// must pin, the stem the socket and unit share, and the line the unit carries as `Description=`.
#[test]
fn the_daemon_reports_the_doors_it_declares_and_serves_none() {
    // Its own runtime directory, so if it ever did bind, it binds here and not over the socket of a
    // daemon the developer has running.
    let dir = std::env::temp_dir().join(format!("mcp-doors-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp runtime dir");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_demod"))
        .env("XDG_RUNTIME_DIR", &dir)
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_PID")
        .arg("--doors")
        .output()
        .expect("the daemon runs");
    assert!(out.status.success(), "{out:?}");

    // It answered and left, rather than going on to serve. `output()` returning at all is most of the
    // proof; that no socket appeared is the rest.
    assert!(
        !dir.join("mcp-demo.sock").exists(),
        "--doors bound a socket instead of only reporting"
    );
    let _ = std::fs::remove_dir_all(&dir);

    let said = String::from_utf8_lossy(&out.stdout);
    let doors: Vec<Vec<&str>> = said.lines().map(|l| l.split('\t').collect()).collect();
    assert_eq!(doors.len(), 2, "demo declares two doors: {said}");

    // The bare door answers to `main`, because a socket with no suffix still needs a name to be passed
    // under, and the daemon looks for that one.
    assert_eq!(
        doors[0],
        // The third field lists the tools whose every call a client must put to the person; the demo
        // marks none.
        ["main", "mcp-demo", "", "demo MCP - the main door"],
        "{said}"
    );
    assert_eq!(doors[1][0], "admin", "{said}");
    assert_eq!(doors[1][1], "mcp-demo-admin", "{said}");
    assert!(doors[1][3].contains("notebook"), "{said}");
}

/// A new connection can open and call a tool. `open()` already checks the version on the wire, so this
/// only checks that the daemon names itself and the write succeeds.
#[test]
fn a_fresh_connection_can_open_and_call_a_tool() {
    let d = daemon();
    let mut c = d.connect();

    assert_eq!(c.open()["name"], "demo");
    assert!(c.text("write", json!({ "text": "buy milk" })).contains("0"));
}

/// Two connections share one notebook. What the first writes, the second reads.
#[test]
fn the_notebook_is_shared_by_every_connection() {
    let d = daemon();
    let mut first = d.connect();
    first.open();
    let mut second = d.connect();
    second.open();

    first.text("write", json!({ "text": "buy milk" }));

    let seen = second.tool("read_all", json!({}));
    assert_eq!(seen["result"]["structuredContent"]["count"], 1);
    assert_eq!(
        seen["result"]["structuredContent"]["notes"][0]["text"],
        "buy milk"
    );
}

/// A tool that declares an output schema must answer with data that fits it, and the lib sends that data
/// twice: as `structuredContent`, and serialised into a text block for a client that reads only
/// `content`.
#[test]
fn a_tool_can_answer_with_structured_data_it_promised_the_shape_of() {
    let d = daemon();
    let mut c = with_a_note(&d);

    let read_all = c
        .list_all("tools/list", "tools")
        .into_iter()
        .find(|t| t["name"] == "read_all")
        .expect("read_all is listed");
    assert_eq!(
        read_all["outputSchema"]["properties"]["count"]["type"],
        "integer"
    );
    assert_eq!(read_all["title"], "Read the notebook");
    assert_eq!(read_all["annotations"]["readOnlyHint"], true);

    let answered = c.tool("read_all", json!({}));
    assert_eq!(answered["result"]["structuredContent"]["count"], 1);
    let text = answered["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("buy milk"), "{text}");
}

/// `latest` returns a link to the note, not its text. The test follows the link and reads the note it
/// points to.
#[test]
fn a_tool_can_point_at_a_resource_instead_of_carrying_it() {
    let d = daemon();
    let mut c = with_a_note(&d);

    let answered = c.tool("latest", json!({}));
    let link = &answered["result"]["content"][0];
    assert_eq!(link["type"], "resource_link");
    assert_eq!(link["uri"], "mcp://note/0");

    assert_eq!(c.resource("mcp://note/0")["text"], "buy milk");
}

/// `fails` returns an error message. It comes back as a normal result with `isError` set, not a
/// JSON-RPC error.
#[test]
fn a_failing_tool_answers_the_model_rather_than_breaking_the_call() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    let reply = c.tool("fails", json!({}));
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["isError"], true);
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("on purpose")
    );
}

/// `clear` deletes every note, so it is only on the admin door. The bare door answers
/// "no such tool: clear"; the admin door runs it.
#[test]
fn the_bare_door_cannot_empty_the_notebook_and_the_admin_door_can() {
    let d = daemon();
    let mut agent = with_a_note(&d);

    assert_eq!(
        agent.tool("clear", json!({}))["error"]["message"],
        "no such tool: clear"
    );

    let mut admin = d.door("admin");
    admin.open();
    assert!(admin.text("clear", json!({})).contains("removed 1"));
    assert_eq!(
        agent.tool("read_all", json!({}))["result"]["structuredContent"]["count"],
        0
    );
}

/// One template shape stands for many resources. The `{id}` arrives as an argument, and a URI the shape
/// does not match is a fault.
#[test]
fn a_template_serves_one_resource_out_of_many() {
    let d = daemon();
    let mut c = with_a_note(&d);
    c.text("write", json!({ "text": "call mum" }));

    let templates = c.list_all("resources/templates/list", "resourceTemplates");
    assert_eq!(templates[0]["uriTemplate"], "mcp://note/{id}");

    assert_eq!(c.resource("mcp://note/1")["text"], "call mum");
    let missing = c.call("resources/read", json!({ "uri": "mcp://note/9" }));
    assert_eq!(missing["error"]["code"], -32602, "{missing}");
}

/// Completion works for both a template variable and a prompt argument, and it narrows as more is typed.
#[test]
fn a_template_and_a_prompt_both_suggest_while_you_type() {
    let d = daemon();
    let mut c = with_a_note(&d);
    c.text("write", json!({ "text": "call mum" }));

    let from_template = c.suggestions(
        json!({ "type": "ref/resource", "uri": "mcp://note/{id}" }),
        "id",
        "",
    );
    assert_eq!(from_template, vec!["0".to_owned(), "1".to_owned()]);

    let narrowed = c.suggestions(json!({ "type": "ref/prompt", "name": "review" }), "id", "1");
    assert_eq!(narrowed, vec!["1".to_owned()]);
}

/// A prompt is picked by a person and turns its arguments into the messages a client drops into the
/// conversation.
#[test]
fn a_prompt_is_built_from_its_arguments() {
    let d = daemon();
    let mut c = with_a_note(&d);

    let prompts = c.list_all("prompts/list", "prompts");
    let review = &prompts[0];
    assert_eq!(review["name"], "review");
    assert_eq!(review["title"], "Review a note");
    assert_eq!(review["arguments"][0]["name"], "id");
    assert_eq!(review["arguments"][0]["required"], true);

    let built = c.prompt("review", json!({ "id": "0" }));
    assert_eq!(built["result"]["messages"][0]["role"], "user");
    assert!(
        built["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("buy milk")
    );
}

/// A missing required argument is a fault, not a result: a prompt is built for a person, with no model
/// waiting to read an error and recover.
#[test]
fn a_prompt_refuses_to_build_without_the_argument_it_requires() {
    let d = daemon();
    let mut c = with_a_note(&d);

    let reply = c.prompt("review", json!({}));
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    assert!(reply["error"]["message"].as_str().unwrap().contains("`id`"));
}

/// A caller gets progress notes and log records only if it asked. The quiet caller gets neither; the
/// asking caller gets both.
#[test]
fn a_long_call_reports_progress_and_talks_to_its_caller_only_when_asked() {
    let d = daemon();

    let mut quiet = d.connect();
    quiet.open();
    quiet.text("slowly", json!({ "steps": 2 }));
    assert!(quiet.seen("notifications/progress").is_empty());
    assert!(quiet.seen("notifications/message").is_empty());

    let mut asking = d.connect();
    asking.open();
    asking.wants_progress();
    asking.wants_logs("info");
    asking.text("slowly", json!({ "steps": 2 }));

    let progress = asking.seen("notifications/progress");
    assert_eq!(progress.len(), 2, "{progress:?}");
    assert_eq!(progress[1]["params"]["progress"], 2.0);
    assert_eq!(progress[1]["params"]["total"], 2.0);

    let said = asking.seen("notifications/message");
    assert!(!said.is_empty(), "a tool must be able to reach its caller");
    assert_eq!(said[0]["params"]["level"], "info");
}

/// Once a caller cancels, the daemon sends nothing more about that request. The tool still finishes, but
/// its reply is dropped instead of sent.
#[test]
fn a_cancelled_call_is_never_spoken_of_again() {
    let d = daemon();
    let mut c = d.connect();
    c.open();
    // Ask for progress, or the tool sends nothing and the assertion below cannot fail. `slowly` reports
    // after every step, so without the cancel this connection would see several notifications.
    c.wants_progress();

    let running = 7;
    c.request(
        running,
        "tools/call",
        json!({ "name": "slowly", "arguments": { "steps": 20 } }),
    );
    std::thread::sleep(std::time::Duration::from_millis(150));
    c.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": running },
    }));

    // A reply carries the id; a progress note names the request in `progressToken` instead. Count both,
    // because "nothing more about that request" covers the reply and the notifications alike.
    fn spoken_of(c: &mcp::testing::Conn, request: i64) -> usize {
        c.notifications()
            .iter()
            .filter(|m| m["id"] == request || m["params"]["progressToken"] == request)
            .count()
    }

    // The connection is still good, and a ping answered here proves the daemon read the cancellation: it
    // handles a notification on the reader thread, before it reads the next line. The steps the tool
    // finished before that point were reported legitimately, so they are the baseline, not a failure.
    //
    // The settle is for one narrow race: `Ctx::notify` reads the cancel flag and then sends, and the
    // reader thread can set the flag in between. That note is owed and on its way, and without a pause
    // it can arrive after the first ping's reply, landing in the second drain and failing the assertion
    // for a step the daemon was entitled to report.
    std::thread::sleep(std::time::Duration::from_millis(50));
    c.call("ping", json!({}));
    let before = spoken_of(&c, running);

    // Long enough for several more steps of a twenty-step call. The tool runs to the end either way, so
    // if the daemon still spoke for a cancelled request, this is where it would show.
    std::thread::sleep(std::time::Duration::from_millis(400));
    c.call("ping", json!({}));
    assert_eq!(
        spoken_of(&c, running),
        before,
        "a cancelled call was spoken of again"
    );
}

/// A door belongs to one daemon. A second daemon on the same runtime directory refuses to start, rather
/// than unlink a socket the first is serving and leave it bound to an inode no client can reach.
#[test]
fn a_second_daemon_refuses_the_door_the_first_holds() {
    let d = daemon();
    // Open a connection first, so the door is certainly bound before the second daemon looks at it.
    let mut c = d.connect();
    c.open();

    let second = std::process::Command::new(env!("CARGO_BIN_EXE_demod"))
        .env("XDG_RUNTIME_DIR", &d.dir)
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_PID")
        .output()
        .expect("start a second demod");

    assert_eq!(
        second.status.code(),
        Some(2),
        "a daemon that cannot have its door exits 2, so the unit does not restart it"
    );
    let said = String::from_utf8_lossy(&second.stderr);
    assert!(
        said.contains("has this door") || said.contains("already being served"),
        "the reason must name the conflict: {said}"
    );

    // The first daemon kept its door through all of that.
    assert!(c.call("ping", json!({}))["result"].is_object());
}

/// Unparseable input is answered, not ignored, and the answer carries the null id JSON-RPC requires when
/// the request's own id could not be read.
#[test]
fn invalid_json_is_answered_with_a_parse_error() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    c.send_raw("{ this is not json }\n");
    let reply = c.recv();
    assert_eq!(reply["error"]["code"], -32700, "{reply}");
    assert!(reply["id"].is_null(), "the id must be null: {reply}");

    // The connection survives: one bad line is that caller's mistake, not the end of the conversation.
    assert!(c.call("ping", json!({}))["result"].is_object());
}

/// Past the in-flight limit the daemon refuses plainly and keeps serving, rather than spawning threads
/// without bound.
#[test]
fn too_many_requests_at_once_are_refused_and_the_connection_survives() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    // Comfortably more than the daemon will run at once, all held open together: each `slowly` takes
    // about a second, so they are still in flight when the last request arrives. The exact limit is the
    // lib's own and is not repeated here - what this test is about is that going past it is refused
    // plainly, not where the line happens to sit. Ids well clear of the ones `Conn` issues for `call`,
    // so nothing here can be mistaken for the ping below.
    const FIRST: i64 = 1000;
    const MANY: i64 = 200;
    for id in FIRST..FIRST + MANY {
        c.request(
            id,
            "tools/call",
            json!({ "name": "slowly", "arguments": { "steps": 10 } }),
        );
    }

    let mut refused = 0;
    let mut answered = 0;
    for _ in 0..MANY {
        match c.recv()["error"]["code"] == -32000 {
            true => refused += 1,
            false => answered += 1,
        }
    }
    assert!(refused > 0, "past the limit nothing was refused");
    assert!(answered > 0, "everything was refused, so nothing ran");
    // The refusal is per request. The connection is still the same one, and still works.
    assert!(c.call("ping", json!({}))["result"].is_object());
}

/// A subscribed page is told about a change another connection made, and stops being told once it
/// unsubscribes.
#[test]
fn a_page_hears_about_a_change_until_it_stops_watching() {
    let d = daemon();

    let mut page = d.connect();
    page.open();
    let watching = page.watch(&[NOTES]);

    let mut agent = d.connect();
    agent.open();
    agent.text("write", json!({ "text": "buy milk" }));
    page.expect_update(NOTES);
    assert_eq!(page.resource(NOTES)["notes"][0], "buy milk");

    page.unwatch(&watching, &[NOTES]);
    page.forget_notifications();
    agent.text("write", json!({ "text": "call mum" }));
    page.expect_no_update(NOTES);
}

/// A change reaches only the connections that subscribed. A connection that watched nothing hears
/// nothing.
#[test]
fn nobody_is_told_about_a_resource_they_did_not_subscribe_to() {
    let d = daemon();

    let mut quiet = d.connect();
    quiet.open();

    let mut agent = d.connect();
    agent.open();
    agent.text("write", json!({ "text": "buy milk" }));

    quiet.expect_no_update(NOTES);
}

/// The status card counts the connections that are open, and a closed one stops being counted.
#[test]
fn the_status_resource_counts_the_connections_that_are_really_open() {
    let d = daemon();
    let mut one = d.connect();
    one.open();

    assert_eq!(one.resource(mcp::STATUS)["connections"], 1);
    {
        let mut two = d.connect();
        two.open();
        assert_eq!(two.resource(mcp::STATUS)["connections"], 2);
    }
    // `two` has dropped now; the count must fall back to one. A closed connection counted forever would
    // be a ghost squatting in a slot.
    for _ in 0..50 {
        if one.resource(mcp::STATUS)["connections"] == 1 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("a closed connection was still being counted");
}

/// End of input means "no more requests", not "I have gone". A one-shot pipe closes its write half and
/// then waits for the reply, so a half-closed connection is still owed its answer. This was broken once,
/// by treating end of input as a cancellation, and every one-shot command printed nothing.
#[test]
fn a_client_that_has_finished_asking_still_gets_its_answer() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    c.request(
        9,
        "tools/call",
        json!({ "name": "write", "arguments": { "text": "buy milk" } }),
    );
    c.done_sending();

    loop {
        let msg = c.recv();
        if msg["id"] == 9 {
            assert_eq!(msg["result"]["isError"], false, "{msg}");
            return;
        }
    }
}

/// An ordinary resource list fits on one page. Invalid cursors are still refused.
#[test]
fn an_ordinary_list_fits_one_page_and_rejects_invalid_cursors() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    let first = c.call("resources/list", json!({}));
    let page = first["result"]["resources"].as_array().unwrap().len();
    assert_eq!(first["result"].get("nextCursor"), None, "{first}");

    let uris: Vec<String> = c
        .list_all("resources/list", "resources")
        .iter()
        .map(|r| r["uri"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        uris.len(),
        page,
        "the first page must contain every resource"
    );
    for wanted in [mcp::STATUS, NOTES, "mcp://notes.txt", "mcp://readme"] {
        assert_eq!(
            uris.iter().filter(|u| *u == wanted).count(),
            1,
            "{wanted} must appear exactly once in {uris:?}"
        );
    }

    for bad in ["nonsense", "999"] {
        let reply = c.call("resources/list", json!({ "cursor": bad }));
        assert_eq!(reply["error"]["code"], -32602, "{bad}: {reply}");
    }
}

/// The full round trip - read, parse, dispatch, reply, write - over the real path, with a guard that
/// fails if it regresses past a millisecond. Print the timing with `cargo test -- --nocapture perf`.
///
/// The test keeps the fastest of several batches. Load from other programs only adds time, so the
/// fastest batch is the cost of the path itself, and a busy machine does not fail the test.
#[test]
fn a_tool_call_costs_well_under_a_millisecond() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    let (batches, rounds) = (200, 10);
    let mut each = std::time::Duration::MAX;
    for _ in 0..batches {
        let started = std::time::Instant::now();
        for _ in 0..rounds {
            c.tool("read_all", json!({}));
        }
        each = each.min(started.elapsed() / rounds);
    }

    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    println!(
        "tools/call round trip: {each:?} ({profile} build, fastest of {batches} batches of {rounds})"
    );
    assert!(
        each < std::time::Duration::from_millis(1),
        "a tool call took {each:?}, which is too slow to build on"
    );
}

/// One connection may hold several subscriptions, and every update names the one that asked for it. This
/// is the newer protocol's alone; the older one has a single implicit subscription.
#[test]
#[cfg(feature = "modern")]
fn two_subscriptions_on_one_connection_are_told_apart_by_their_id() {
    let d = daemon();

    let mut page = d.connect();
    page.open();
    let notes = page.watch(&[NOTES]);
    let status = page.watch(&[mcp::STATUS]);
    assert_ne!(notes, status, "each subscription needs its own id");

    let mut agent = d.connect();
    agent.open();
    agent.text("write", json!({ "text": "buy milk" }));

    let told_notes = page.expect_update(NOTES);
    let told_status = page.expect_update(mcp::STATUS);
    let id =
        |v: &mcp::Value| v["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"].clone();
    assert_eq!(id(&told_notes), notes);
    assert_eq!(id(&told_status), status);
}

/// Each door says what it is for, and the two say different things.
///
/// `instructions` is the note handed to the model when a connection opens. It is per door because
/// everything else a door offers is: the admin door here serves one tool the other does not, and a
/// client that arrived there should not be told to start by reading a notebook it cannot write to.
/// Nothing tested this before the doors could differ, so this is the first test of the field at all.
#[test]
fn each_door_says_what_it_is_for() {
    let daemon = daemon();

    let mut main = daemon.connect();
    main.open();
    let mut admin = daemon.door("admin");
    admin.open();

    let on_main = main
        .instructions()
        .expect("the bare door sends the backend's own text");
    let on_admin = admin.instructions().expect("the admin door sends its own");

    // The bare door declares none of its own, so it falls back to `Mcp::instructions`.
    assert!(on_main.contains("notebook"), "{on_main}");
    assert!(on_main.contains("mcp://note/"), "{on_main}");

    // The admin door overrides it, and names the tool only it has.
    assert!(on_admin.contains("clear"), "{on_admin}");
    assert_ne!(on_main, on_admin, "both doors sent the same text");

    // The override replaces rather than appends: a door that speaks for itself speaks only for
    // itself, so its text is not the backend's with something added.
    assert!(
        !on_admin.contains("read_all"),
        "the admin text carries the bare door's: {on_admin}"
    );
}

/// A door's tool list can change, and the daemon says so without being told to.
///
/// Three things have to hold together. The list a client is served must follow the switch; a tool that
/// has left the list must be refused exactly as a name that was never declared; and every client whose
/// door can change must be told, so it re-lists rather than holding a list that is quietly wrong. The
/// backend announces nothing - `set_writable` only flips a flag.
#[test]
fn a_tool_list_that_changes_says_so_without_being_asked() {
    let d = daemon();
    let mut main = d.connect();
    main.open();
    main.wants_list_changes();
    let mut admin = d.door("admin");
    admin.open();
    admin.wants_list_changes();

    let listed = |c: &mut mcp::testing::Conn| -> Vec<String> {
        c.list_all("tools/list", "tools")
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_owned))
            .collect()
    };

    assert!(
        listed(&mut main).contains(&"write".to_owned()),
        "write starts on offer"
    );
    assert_eq!(
        main.tool("write", json!({ "text": "before" }))["result"]["isError"],
        false
    );

    admin.text("set_writable", json!({ "writable": false }));

    let now = listed(&mut main);
    assert!(
        !now.contains(&"write".to_owned()),
        "write is still listed: {now:?}"
    );
    // One tool left, not the list.
    assert!(now.contains(&"read_all".to_owned()), "{now:?}");

    // Refused the way a tool that never existed is: a protocol error, not a tool result that ran and
    // failed. Those are different answers and this is the one that says the door has no such tool.
    let refused = main.tool("write", json!({ "text": "after" }));
    assert!(
        refused.get("result").is_none(),
        "a tool off the list ran: {refused}"
    );
    let never = main.tool("no_such_thing_at_all", json!({}));
    assert_eq!(refused["error"]["code"], never["error"]["code"]);
    assert_eq!(
        main.tool("read_all", json!({}))["result"]["structuredContent"]["count"],
        1
    );

    // The main door was told, unasked, because its tools are asked for.
    let told = main.seen("notifications/tools/list_changed");
    assert_eq!(told.len(), 1, "the main door was told {} times", told.len());

    // The admin door was not: its own tools are fixed, so it advertised no listChanged and nothing
    // about it moved.
    assert!(admin.seen("notifications/tools/list_changed").is_empty());

    // Switching back restores both, and says so again.
    admin.text("set_writable", json!({ "writable": true }));
    assert!(listed(&mut main).contains(&"write".to_owned()));
    assert_eq!(main.seen("notifications/tools/list_changed").len(), 2);
}

/// Only a door that can change advertises `listChanged`, which is what makes one broadcast harmless:
/// a client on a fixed door installs no refresh handler, so what it is sent it ignores.
#[test]
fn only_a_door_whose_lists_can_change_promises_a_list_changed() {
    let d = daemon();

    let mut main = d.connect();
    main.open();
    let mut admin = d.door("admin");
    admin.open();

    assert_eq!(
        main.capabilities()["tools"]["listChanged"],
        true,
        "the main door's tools are asked for"
    );
    assert_eq!(
        admin.capabilities()["tools"].get("listChanged"),
        None,
        "the admin door's tools are fixed, so it promises nothing it cannot send"
    );
    // Neither door's resources or prompts are asked for, so neither claims those.
    assert_eq!(main.capabilities()["resources"].get("listChanged"), None);
}

/// What a door acknowledges is exactly what it will send.
///
/// The acknowledgement is a contract. Naming a list the daemon then stays silent about would have a
/// client waiting for a notification that never comes; staying silent about one it then sends would
/// have the daemon contradict what it had just said. Both halves are checked here, on the door that
/// can change its tools and on the door that cannot.
#[cfg(feature = "modern")]
#[test]
fn a_door_acknowledges_exactly_the_list_changes_it_can_send() {
    let d = daemon();

    let mut main = d.connect();
    main.open();
    main.wants_list_changes();
    let acked = main
        .seen("notifications/subscriptions/acknowledged")
        .last()
        .expect("the main door acknowledged")["params"]["notifications"]
        .clone();
    // Its tools are asked for, so it says so. Its resources and prompts are `const`, so it does not.
    assert_eq!(acked["toolsListChanged"], true, "{acked}");
    assert_eq!(acked.get("resourcesListChanged"), None, "{acked}");
    assert_eq!(acked.get("promptsListChanged"), None, "{acked}");

    let mut admin = d.door("admin");
    admin.open();
    admin.wants_list_changes();
    let acked = admin
        .seen("notifications/subscriptions/acknowledged")
        .last()
        .expect("the admin door acknowledged")["params"]["notifications"]
        .clone();
    // Every list on this door is fixed, so it promises nothing at all.
    assert_eq!(acked.get("toolsListChanged"), None, "{acked}");

    // And the promise holds: the door that said yes is told, the door that said nothing is not.
    admin.text("set_writable", json!({ "writable": false }));
    let _ = main.list_all("tools/list", "tools");
    assert_eq!(main.seen("notifications/tools/list_changed").len(), 1);
    assert!(admin.seen("notifications/tools/list_changed").is_empty());
}

/// On the newer protocol there is no `initialize`, so a client that sends one is refused with an error
/// that names the call to make instead, rather than being left to guess. This is what a `--modern`
/// daemon tells an old client such as OpenCode, and it used to be checked only by `cargo xtask verify`
/// through the real client, which is flaky about which doors it lists. The refusal is the lib's, so demo
/// proves it for every backend.
#[cfg(feature = "modern")]
#[test]
fn the_modern_build_refuses_the_initialize_handshake() {
    let d = daemon();
    let mut c = d.connect();
    let reply = c.call(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "an old client", "version": "0" }
        }),
    );
    assert_eq!(reply["error"]["code"], -32601, "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("server/discover")),
        "the refusal must name the call to make instead: {reply}"
    );
}
