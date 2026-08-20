//! What the demo exists to show: one minimal example of every MCP feature this workspace serves.
//!
//! Every test drives the real binary over a real socket, and none of them names a protocol version.
//! The suite runs twice - once for each build - and passing both ways is the evidence that a backend's
//! source is the same whichever protocol carries it.

use mcp::json;
use mcp::testing::Daemon;

const NOTES: &str = "mcp://notes";

fn daemon() -> Daemon {
    Daemon::start(env!("CARGO_BIN_EXE_demod"), "demo")
}

/// A connection that has opened and has one note in the notebook, which most tests want.
fn with_a_note(d: &Daemon) -> mcp::testing::Conn {
    let mut c = d.connect();
    c.open();
    c.text("write", json!({ "text": "buy milk" }));
    c
}

#[test]
fn a_fresh_connection_can_open_and_call_a_tool() {
    let d = daemon();
    let mut c = d.connect();

    // `open()` speaks whichever protocol this build serves and checks the version on the wire, so the
    // only thing left to assert here is that the daemon named itself.
    assert_eq!(c.open()["name"], "demo");
    assert!(c.text("write", json!({ "text": "buy milk" })).contains("0"));
}

/// One daemon per user is why this project exists: what one connection writes, another
/// one can read, with no coordination between them.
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

/// A tool that declares an output schema must answer with data that fits it, and the lib sends that
/// data twice: as `structuredContent`, and serialised into a text block for a client that reads only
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

/// A large thing travels by reference. The caller reads the uri when it wants the content, and nothing
/// it may not need is copied into the answer.
#[test]
fn a_tool_can_point_at_a_resource_instead_of_carrying_it() {
    let d = daemon();
    let mut c = with_a_note(&d);

    let answered = c.tool("latest", json!({}));
    let link = &answered["result"]["content"][0];
    assert_eq!(link["type"], "resource_link");
    assert_eq!(link["uri"], "mcp://note/0");

    // The link is not decoration: the uri it names really is readable.
    assert_eq!(c.resource("mcp://note/0")["text"], "buy milk");
}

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

/// A door is its tool list. Emptying the notebook is destructive, so it lives where a person reaches
/// it and an agent does not.
#[test]
fn the_everyday_door_cannot_empty_the_notebook_and_the_admin_door_can() {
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

/// One shape stands for many resources. The variables in the uri arrive as arguments, so a template
/// read is written exactly like a tool.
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

/// A prompt is picked by a person, where a tool is called by the model. It answers with the messages
/// to put into the conversation.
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

/// A prompt is built for a person, not read by a model that can recover, so a missing argument is a
/// fault rather than a result.
#[test]
fn a_prompt_refuses_to_build_without_the_argument_it_requires() {
    let d = daemon();
    let mut c = with_a_note(&d);

    let reply = c.prompt("review", json!({}));
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    assert!(reply["error"]["message"].as_str().unwrap().contains("`id`"));
}

/// Nothing is sent unless the caller asked for it. That is the same rule as a subscription, applied to
/// one call: a tool may report freely, and a caller that said nothing hears nothing.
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

/// Once a caller has cancelled, the protocol forbids another word about that request. The reply the
/// tool eventually produces is written to nobody.
#[test]
fn a_cancelled_call_is_never_spoken_of_again() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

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

    // The connection is still good, and answering this proves the daemon read the cancellation: a
    // notification is handled on the reader thread, before the next line is read.
    c.call("ping", json!({}));
    std::thread::sleep(std::time::Duration::from_millis(400));
    c.call("ping", json!({}));

    let spoken = c
        .notifications()
        .iter()
        .filter(|m| m["id"] == running)
        .count();
    assert_eq!(spoken, 0, "a cancelled call was answered anyway");
}

/// A subscription means somebody is watching. The daemon tells the watcher about a change somebody
/// else made, and stops the moment the watching ends.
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
    // `two` is gone now; the registry must have noticed. A closed connection counted forever would be
    // a ghost squatting in a slot.
    for _ in 0..50 {
        if one.resource(mcp::STATUS)["connections"] == 1 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("a closed connection was still being counted");
}

/// End of input means "no more requests", never "I have gone". A one-shot pipe closes its write half
/// the moment the input ends and then waits for the answer, which is how `echo ... | mcpcat demo` works
/// and how the examples in the README are written.
///
/// This has been broken once, by treating end of input as a cancellation. Every reply was silently
/// dropped and every one-shot command printed nothing.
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

/// A list too long for one page is answered in several, and a client follows the cursor to the end.
///
/// The page is deliberately small, so this is not a corner the daemon only reaches under test: every
/// `tools/list` and `resources/list` the demo answers really is paginated.
#[test]
fn a_list_that_does_not_fit_one_page_is_followed_by_its_cursor() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    // The first page must offer a cursor, and it must not be the whole list.
    let first = c.call("resources/list", json!({}));
    let page = first["result"]["resources"].as_array().unwrap().len();
    let cursor = first["result"]["nextCursor"]
        .as_str()
        .unwrap_or_else(|| panic!("the first page must offer a cursor: {first}"))
        .to_owned();

    // Following it to the end must yield every resource exactly once, and no more pages.
    let uris: Vec<String> = c
        .list_all("resources/list", "resources")
        .iter()
        .map(|r| r["uri"].as_str().unwrap().to_owned())
        .collect();
    assert!(uris.len() > page, "the list must span more than one page");
    for wanted in [mcp::STATUS, NOTES, "mcp://notes.txt", "mcp://readme"] {
        assert_eq!(
            uris.iter().filter(|u| *u == wanted).count(),
            1,
            "{wanted} must appear exactly once in {uris:?}"
        );
    }

    // The last page must not invite another request.
    let last = c.call("resources/list", json!({ "cursor": cursor }));
    assert_eq!(last["result"].get("nextCursor"), None, "{last}");

    // A cursor we did not issue is refused, rather than silently restarting from the beginning -
    // which would loop a paging client forever.
    for bad in ["nonsense", "999"] {
        let reply = c.call("resources/list", json!({ "cursor": bad }));
        assert_eq!(reply["error"]["code"], -32602, "{bad}: {reply}");
    }
}

/// Real measurement where the plan only guessed: the full round trip - read, parse, dispatch, reply,
/// write - over the genuine path, and a regression guard on top. Timings print with
/// `cargo test -- --nocapture perf`.
#[test]
fn a_tool_call_costs_well_under_a_millisecond() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    let rounds = 2_000;
    let started = std::time::Instant::now();
    for _ in 0..rounds {
        c.tool("read_all", json!({}));
    }
    let each = started.elapsed() / rounds;

    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    println!("tools/call round trip: {each:?} ({profile} build, {rounds} rounds)");
    assert!(
        each < std::time::Duration::from_millis(1),
        "a tool call took {each:?}, which is too slow to build on"
    );
}

/// One connection may hold several subscriptions, and every notification names the one that asked for
/// it. The older protocol has a single implicit subscription, so this is the newer one's alone.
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
