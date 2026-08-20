//! Exercises the real binary over the real socket. The assertions are about the spine's promises, not
//! about these placeholder tools, so they must keep passing once the real tools land.

use std::thread;
use std::time::{Duration, Instant};

use mcp::json;
use mcp::testing::Daemon;

fn daemon() -> Daemon {
    Daemon::start(env!("CARGO_BIN_EXE_liebefechtend"), "liebefechten")
}

#[test]
fn a_fresh_connection_can_handshake_and_call_a_tool() {
    let d = daemon();
    let mut c = d.door("readonly");

    let reply = c.initialize();
    assert_eq!(reply["result"]["serverInfo"]["name"], "liebefechten");
    assert_eq!(reply["result"]["protocolVersion"], "2025-11-25");

    assert_eq!(c.text("greet", json!({ "who": "Eivind" })), "hello Eivind");
    assert_eq!(c.text("greet", json!({})), "hello world");
}

#[test]
fn each_door_serves_its_own_tools_and_they_all_reach_one_daemon() {
    let d = daemon();

    let names = |c: &mut mcp::testing::Conn| -> Vec<String> {
        c.call("tools/list", json!({}))["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    };

    let mut read = d.door("readonly");
    read.initialize();
    let there = names(&mut read);
    assert!(there.contains(&"greet".to_owned()), "{there:?}");
    // The point of the split: nothing that can block on a far end is reachable from here.
    assert!(!there.contains(&"slow".to_owned()), "{there:?}");
    assert!(!there.contains(&"set_greeting".to_owned()), "{there:?}");

    let mut live = d.door("live");
    live.initialize();
    let there = names(&mut live);
    assert!(there.contains(&"slow".to_owned()), "{there:?}");
    assert!(!there.contains(&"greet".to_owned()), "{there:?}");

    let mut caption = d.door("caption");
    caption.initialize();
    let there = names(&mut caption);
    assert!(there.contains(&"caption".to_owned()), "{there:?}");
    assert!(!there.contains(&"greet".to_owned()), "{there:?}");

    // A tool served elsewhere is refused exactly as one that exists nowhere.
    assert_eq!(
        read.tool("set_greeting", json!({ "text": "yo" }))["error"]["message"],
        "no such tool: set_greeting"
    );

    // ...and the doors are four ways into *one* daemon: a change made through admin is already true
    // on readonly. A second process would be precisely the failure this design exists to prevent.
    let mut admin = d.door("admin");
    admin.initialize();
    assert!(
        admin
            .text("set_greeting", json!({ "text": "yo" }))
            .contains("yo")
    );
    assert_eq!(read.text("greet", json!({ "who": "you" })), "yo you");
}

#[test]
fn a_slow_call_does_not_block_the_connection_it_arrived_on() {
    let d = daemon();
    let mut probe = d.door("live");
    probe.initialize();

    // The slow request gets a dedicated connection, so the timing that follows measures a truly
    // independent session rather than two requests queued on one reader.
    let mut worker = d.door("live");
    worker.initialize();
    let running = thread::spawn(move || worker.text("slow", json!({ "seconds": 3 })));

    thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    probe.call("tools/list", json!({}));
    let waited = started.elapsed();

    assert!(
        waited < Duration::from_secs(1),
        "tools/list waited {waited:?} behind a sleeping call"
    );
    assert!(running.join().unwrap().contains("slept 3s"));
}

#[test]
fn two_calls_on_one_connection_come_back_in_whatever_order_they_finish() {
    let d = daemon();
    let mut c = d.door("live");
    c.initialize();

    // Both requests are live at once, the slow one sent first — replies are matched by id, never
    // assumed to arrive in send order.
    c.send(
        &json!({ "jsonrpc": "2.0", "id": 100, "method": "tools/call",
                    "params": { "name": "slow", "arguments": { "seconds": 2 } } }),
    );
    c.send(
        &json!({ "jsonrpc": "2.0", "id": 101, "method": "tools/call",
                    "params": { "name": "slow", "arguments": { "seconds": 0 } } }),
    );

    let first = c.recv();
    assert_eq!(first["id"], 101, "the quick call should answer first");
    assert_eq!(c.recv()["id"], 100);
}

#[test]
fn a_failing_tool_reaches_the_caller_as_a_readable_result() {
    let d = daemon();
    let mut c = d.door("readonly");
    c.initialize();

    let reply = c.tool("fail", json!({}));
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["isError"], true);
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("deliberately")
    );
}

#[test]
fn a_second_daemon_refuses_rather_than_stealing_the_socket() {
    let d = daemon();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_liebefechtend"))
        .env("XDG_RUNTIME_DIR", &d.dir)
        .env_remove("LISTEN_FDS")
        .output()
        .expect("run a second one");

    assert!(
        !out.status.success(),
        "the second daemon should have failed"
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("already being served"), "{said}");

    // The original daemon is untouched and still answering.
    let mut c = d.door("readonly");
    c.initialize();
    assert_eq!(c.text("greet", json!({})), "hello world");
}
