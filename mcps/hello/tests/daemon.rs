//! Integration tests for the tools-only backend, over live Unix domain sockets.
//!
//! They drive the real binary, so what they prove is what a client would see. Most of the protocol is
//! proved once in `mcps/demo/tests/daemon.rs`; these tests assert the two things this backend is for -
//! a door that serves tools and declares nothing else still answers correctly, and two doors on one
//! daemon serve different tools over the same state.

use mcp::json;
use mcp::testing::Daemon;

fn daemon() -> Daemon {
    Daemon::start(env!("CARGO_BIN_EXE_hellod"), "hello")
}

fn names(items: &[mcp::Value], field: &str) -> Vec<String> {
    items
        .iter()
        .map(|i| i[field].as_str().expect("a string").to_owned())
        .collect()
}

#[test]
fn a_fresh_connection_can_open_and_call_a_tool() {
    let d = daemon();
    let mut c = d.connect();

    assert_eq!(c.open()["name"], "hello");
    assert_eq!(c.text("greet", json!({ "name": "Ada" })), "Hello, Ada!");
}

#[test]
fn a_tool_that_takes_no_arguments_answers_the_same_way() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    let said = c.text("uptime", json!({}));
    let seconds = said
        .strip_prefix("up for ")
        .and_then(|rest| rest.strip_suffix(" s"))
        .unwrap_or_else(|| panic!("{said}"));
    assert!(seconds.parse::<u64>().is_ok(), "{said}");
}

/// A missing argument is the tool's own answer, never a transport failure: the model reads why and
/// can call again with the argument.
#[test]
fn a_missing_argument_comes_back_as_a_failed_call() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    let reply = c.tool("greet", json!({}));
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["isError"], true);
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("`name`"),
        "{reply}"
    );
}

#[test]
fn the_everyday_door_lists_its_two_tools_and_says_what_they_do_to_the_world() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    let tools = c.list_all("tools/list", "tools");
    assert_eq!(names(&tools, "name"), ["greet", "uptime"]);

    let greet = &tools[0];
    assert_eq!(greet["title"], "Say hello");
    assert_eq!(greet["annotations"]["readOnlyHint"], true);
    assert_eq!(greet["inputSchema"]["required"][0], "name");
}

/// The point of this backend: everything it does not declare is simply absent. A client that asks
/// anyway is answered with an empty list, not an error.
#[test]
fn a_door_with_only_tools_offers_no_resource_of_its_own_and_no_prompt() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    let resources = c.list_all("resources/list", "resources");
    assert_eq!(
        names(&resources, "uri"),
        [mcp::STATUS],
        "only the status every door gets for free"
    );
    assert!(
        c.list_all("resources/templates/list", "resourceTemplates")
            .is_empty()
    );
    assert!(c.list_all("prompts/list", "prompts").is_empty());
}

/// A backend that overrides nothing still has a status card, because the spine fills it in.
#[test]
fn the_status_names_the_backend_even_though_it_adds_no_fields_of_its_own() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    let status = c.resource(mcp::STATUS);
    assert_eq!(status["name"], "hello");
    assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(status["connections"], 1);
}

#[test]
fn a_tool_no_door_has_is_refused_by_name() {
    let d = daemon();
    let mut c = d.connect();
    c.open();

    let reply = c.tool("clear", json!({}));
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    assert_eq!(reply["error"]["message"], "no such tool: clear");
}

/// The doors do not nest, so each one is refused the other's tools - and the refusal is the same
/// words either way, because "no such tool" is the honest answer from that connection's viewpoint.
#[test]
fn neither_door_can_call_the_other_ones_tools() {
    let d = daemon();
    let mut everyday = d.connect();
    everyday.open();
    let mut admin = d.door("admin");
    admin.open();

    assert_eq!(
        everyday.tool("set_greeting", json!({ "word": "Hei" }))["error"]["message"],
        "no such tool: set_greeting"
    );
    assert_eq!(
        admin.tool("greet", json!({ "name": "Ada" }))["error"]["message"],
        "no such tool: greet"
    );
    assert_eq!(
        names(&admin.list_all("tools/list", "tools"), "name"),
        ["set_greeting"]
    );
}

/// One daemon behind both sockets: what a person sets on the admin door is what the agent on the
/// everyday door says next.
#[test]
fn what_the_admin_door_sets_the_everyday_door_uses() {
    let d = daemon();
    let mut everyday = d.connect();
    everyday.open();
    assert_eq!(
        everyday.text("greet", json!({ "name": "Ada" })),
        "Hello, Ada!"
    );

    let mut admin = d.door("admin");
    admin.open();
    assert!(
        admin
            .text("set_greeting", json!({ "word": "Hei" }))
            .contains("`Hei`")
    );

    assert_eq!(
        everyday.text("greet", json!({ "name": "Ada" })),
        "Hei, Ada!"
    );
}

/// A setting a person can get wrong is checked where it is set, and the answer says what is wrong.
#[test]
fn the_admin_door_refuses_an_empty_greeting() {
    let d = daemon();
    let mut admin = d.door("admin");
    admin.open();

    let reply = admin.tool("set_greeting", json!({ "word": "   " }));
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not empty space"),
        "{reply}"
    );
}
