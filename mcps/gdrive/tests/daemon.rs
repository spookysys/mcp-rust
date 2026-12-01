//! Integration tests for the Drive backend, each driving the real binary over a real socket.
//!
//! No test here reaches Google. What is tested is everything up to the moment a request would be sent:
//! which tools each door offers, what the status card says, and that a tool called before the account
//! is set up says so in a sentence a person can act on rather than hanging or panicking. The work
//! either side of that - building a query, telling a readable file from a binary one, choosing a path
//! that overwrites nothing - is tested in the unit tests beside the code.
//!
//! Nothing here calls `set_client` or `set_account` either, and that is deliberate: both write to the
//! login keyring, and a test run must not leave a credential in a person's keyring or ask them to
//! unlock it. `mcps/caldav` draws the same line in the same place.
//!
//! The daemon keeps its settings under `$XDG_CONFIG_HOME`, so this binary points that at a directory
//! of its own before it starts anything. Otherwise a test run would rewrite the developer's real
//! Google account, which is the sort of thing you only notice afterwards.

use std::sync::{Mutex, MutexGuard, Once};

use mcp::json;
use mcp::testing::{Conn, Daemon};

/// A daemon, and the lock that makes this test the only one running.
///
/// Every daemon here reads the same settings file, because they live under `$XDG_CONFIG_HOME` and that
/// is one directory per process, not one per test. The same lock is what makes setting the variable
/// safe: a child inherits this process's environment, so the variable has to be set here rather than
/// passed in, and no spawn may run while it is being written.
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

fn daemon() -> Alone {
    static PREPARED: Once = Once::new();
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    let held = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    PREPARED.call_once(|| {
        let settings = mcp::testing::run_dir(env!("CARGO_TARGET_TMPDIR"), "gdrive-tests");
        let _ = std::fs::remove_dir_all(&settings);
        // SAFETY: the lock above means no other thread of this binary is running a test, so none is
        // spawning a process or reading the environment. `Once` means this runs exactly once.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &settings) };
    });
    Alone {
        daemon: Daemon::start(env!("CARGO_BIN_EXE_gdrived"), "gdrive"),
        _held: held,
    }
}

/// The names of the tools a door offers.
fn tool_names(conn: &mut Conn) -> Vec<String> {
    conn.list_all("tools/list", "tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("a name").to_owned())
        .collect()
}

/// What a failed call said, which is where every message a person has to act on arrives.
fn failure(reply: &mcp::Value) -> String {
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    reply["result"]["content"][0]["text"]
        .as_str()
        .expect("a message")
        .to_owned()
}

/// The drive door serves the file and spreadsheet tools, reads before writes, and `authorise` last.
///
/// The order is the requirement, not decoration: a door is sorted by what each tool does to the world,
/// so the reads come first, the two transfers next, then the write that changes a spreadsheet, then
/// the tools that organise files and the two for the bin.
/// `authorise` ends the list because a token that has lapsed stops everything above it, and the agent
/// holding that failure is the one who can open the address.
#[test]
fn the_drive_door_lists_its_tools_with_the_reads_before_the_writes() {
    let daemon = daemon();
    let mut drive = daemon.connect();
    drive.open();

    assert_eq!(
        tool_names(&mut drive),
        [
            "search_files",
            "read_file",
            "read_sheet",
            "download_file",
            "upload_file",
            "update_cell",
            "create_folder",
            "rename_file",
            "move_file",
            "restore_file",
            "trash_file",
            "authorise"
        ]
    );
}

/// The admin door serves the account, and nothing that reaches a file. `authorise` is the one tool the
/// two doors share, because a lapsed token stops the drive door too.
#[test]
fn the_admin_door_serves_the_account_and_nothing_else() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    assert_eq!(
        tool_names(&mut admin),
        [
            "test_connection",
            "offer_tools",
            "authorise",
            "set_client",
            "forget"
        ]
    );
}

/// The doors do not nest. An agent given the drive door cannot change which account this daemon acts
/// as, and a page at the admin door cannot read a file.
#[test]
fn neither_door_can_call_the_other_ones_tools() {
    let daemon = daemon();
    let mut drive = daemon.connect();
    drive.open();
    let mut admin = daemon.door("admin");
    admin.open();

    assert_eq!(
        drive.tool(
            "set_account",
            json!({ "account": "x", "refresh_token": "y" })
        )["error"]["message"],
        "no such tool: set_account"
    );
    assert_eq!(
        admin.tool("search_files", json!({ "query": "roof" }))["error"]["message"],
        "no such tool: search_files"
    );
}

/// The two tools that change something can be hidden, offered with the question forced, or offered
/// plainly, and the reads are never touched by any of it.
///
/// Separate positions rather than an on-off switch, because `hidden` and `enforced` answer different worries:
/// one is "an agent should not have this at all", the other is "it may, if the person says so each
/// time".
#[test]
fn the_tools_that_change_something_can_be_hidden_forced_or_offered_plainly() {
    let daemon = daemon();
    let mut drive = daemon.connect();
    drive.open();
    // The lib tells a door's clients when its list moves, and this is the door whose list moves.
    drive.wants_list_changes();
    let mut admin = daemon.door("admin");
    admin.open();

    let marked = |conn: &mut Conn, name: &str| -> Option<mcp::Value> {
        conn.list_all("tools/list", "tools")
            .iter()
            .find(|tool| tool["name"] == name)
            .map(|tool| tool["_meta"]["anthropic/requiresUserInteraction"].clone())
    };

    // The defaults, which differ on purpose: writing a cell cannot be undone, so the client must ask.
    // An upload and a download ask in words only.
    assert_eq!(marked(&mut drive, "update_cell"), Some(json!(true)));
    assert_eq!(marked(&mut drive, "download_file"), Some(mcp::Value::Null));
    assert_eq!(marked(&mut drive, "upload_file"), Some(mcp::Value::Null));

    // Off takes the tool away entirely, so an agent does not see it and cannot call it.
    admin.tool(
        "offer_tools",
        json!({ "writing": "hidden", "downloading": "hidden" }),
    );
    assert_eq!(marked(&mut drive, "update_cell"), None);
    assert_eq!(marked(&mut drive, "download_file"), None);
    // The way out of a lapsed token is never one of the things that can be taken away.
    assert_eq!(
        marked(&mut drive, "authorise"),
        Some(mcp::Value::Null),
        "authorise must stay offered with everything else hidden"
    );
    assert_eq!(
        drive.tool(
            "update_cell",
            json!({ "spreadsheet_id": "a", "cell": "A1", "value": "x" })
        )["error"]["message"],
        "no such tool: update_cell"
    );

    // `soft` offers them with nothing forced; `enforced` puts every call to the person.
    admin.tool(
        "offer_tools",
        json!({ "writing": "soft", "downloading": "enforced" }),
    );
    assert_eq!(marked(&mut drive, "update_cell"), Some(mcp::Value::Null));
    assert_eq!(marked(&mut drive, "download_file"), Some(json!(true)));

    // The reads were never in this, whatever the switches said.
    for reading in ["search_files", "read_file", "read_sheet"] {
        assert_eq!(
            marked(&mut drive, reading),
            Some(mcp::Value::Null),
            "{reading} must be offered and unforced throughout"
        );
    }

    // The card reports the positions under the names the tool takes, which is what lets the Cockpit
    // form start at the truth instead of at a guess.
    let status = admin.resource(mcp::STATUS);
    assert_eq!(status["writing"], "soft", "{status}");
    assert_eq!(status["downloading"], "enforced", "{status}");

    admin.tool(
        "offer_tools",
        json!({ "writing": "enforced", "downloading": "soft" }),
    );
}

/// The tools that move or bin a file are not on the door until somebody puts them there.
///
/// Moving and binning are offered from the start, and a person can take them off the door. A tool an
/// agent cannot see is one it cannot reach for.
#[test]
fn moving_and_binning_can_be_taken_off_the_door_and_put_back() {
    let daemon = daemon();
    let mut drive = daemon.connect();
    drive.open();
    drive.wants_list_changes();
    let mut admin = daemon.door("admin");
    admin.open();

    let offered = |conn: &mut Conn| -> Vec<String> {
        conn.list_all("tools/list", "tools")
            .iter()
            .map(|tool| tool["name"].as_str().expect("a name").to_owned())
            .collect()
    };

    // Every tool is there from the start.
    let start = offered(&mut drive);
    for there in [
        "search_files",
        "read_file",
        "download_file",
        "upload_file",
        "update_cell",
        "authorise",
        "trash_file",
        "restore_file",
        "move_file",
        "rename_file",
        "create_folder",
    ] {
        assert!(start.contains(&there.to_owned()), "{there}: {start:?}");
    }

    admin.tool(
        "offer_tools",
        json!({ "trashing": "hidden", "organising": "hidden" }),
    );
    let left = offered(&mut drive);
    for hidden in [
        "trash_file",
        "restore_file",
        "move_file",
        "rename_file",
        "create_folder",
    ] {
        assert!(!left.contains(&hidden.to_owned()), "{hidden}: {left:?}");
    }
    assert_eq!(
        drive.tool("trash_file", json!({ "file_id": "x" }))["error"]["message"],
        "no such tool: trash_file"
    );

    let reply = admin.tool(
        "offer_tools",
        json!({ "trashing": "enforced", "organising": "soft" }),
    );
    assert_eq!(
        reply["result"]["isError"], false,
        "offer_tools failed: {reply}"
    );
    let now = offered(&mut drive);
    for there in [
        "trash_file",
        "restore_file",
        "move_file",
        "rename_file",
        "create_folder",
    ] {
        assert!(now.contains(&there.to_owned()), "{there}: {now:?}");
    }

    // Binning is at `enforced`, so the client must put every call to the person. Organising is at
    // `soft`, so it is offered with the question left to the tool's own description.
    let marked = |conn: &mut Conn, name: &str| {
        conn.list_all("tools/list", "tools")
            .iter()
            .find(|tool| tool["name"] == name)
            .map(|tool| tool["_meta"]["anthropic/requiresUserInteraction"].clone())
    };
    assert_eq!(marked(&mut drive, "trash_file"), Some(json!(true)));
    assert_eq!(marked(&mut drive, "move_file"), Some(mcp::Value::Null));
}

/// Every tool behind an Active consent switch carries the consent rule in its own description.
///
/// This is what the `soft` position means. It is called soft consent because the asking is left to the
/// tool's own words rather than forced by the client, so a switchable tool that says nothing offers
/// no consent at all - the dropdown would promise something that does not exist. `download_file` was
/// exactly that until this test was written.
///
/// The list below has to match the switch arms in `drive_tools`. A tool put behind a switch without
/// the rule fails here.
#[test]
fn every_tool_behind_a_consent_switch_says_to_ask_first() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    admin.tool(
        "offer_tools",
        json!({ "trashing": "soft", "organising": "soft", "downloading": "soft", "writing": "soft", "uploading": "soft" }),
    );

    let mut drive = daemon.connect();
    drive.open();
    let tools = drive.list_all("tools/list", "tools");
    let described = |name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("no tool called {name}"))["description"]
            .as_str()
            .expect("a description")
            .to_owned()
    };

    for switched in [
        "update_cell",
        "create_folder",
        "rename_file",
        "move_file",
        "trash_file",
        "restore_file",
        "download_file",
        "upload_file",
    ] {
        let text = described(switched);
        assert!(
            text.contains("said yes to this exact action"),
            "{switched} is behind a switch and never asks: {text}"
        );
        assert!(text.contains("not a yes"), "{switched}: {text}");
    }
    // The tools that only read are behind no switch, so they must not carry it. A rule on everything
    // is a rule nobody reads.
    for reading in ["search_files", "read_file", "read_sheet"] {
        assert!(!described(reading).contains("said yes"), "{reading}");
    }
    // The door names the tools that ask, and says that one yes is enough.
    let instructions = drive.instructions().expect("instructions").to_owned();
    assert!(
        instructions.contains("need the person to say yes"),
        "{instructions}"
    );
    assert!(instructions.contains("`trash_file`"), "{instructions}");

    // In `free` the tool is offered, and neither its description nor the door asks for a yes.
    admin.tool(
        "offer_tools",
        json!({ "trashing": "free", "organising": "free", "downloading": "free", "writing": "free", "uploading": "free" }),
    );
    let mut drive = daemon.connect();
    drive.open();
    for tool in drive.list_all("tools/list", "tools") {
        let text = tool["description"].as_str().expect("a description");
        assert!(!text.contains("said yes"), "{tool}");
        assert!(
            tool["_meta"]
                .get("anthropic/requiresUserInteraction")
                .is_none(),
            "{tool}"
        );
    }
    let instructions = drive.instructions().expect("instructions").to_owned();
    assert!(!instructions.contains("say yes"), "{instructions}");

    admin.tool(
        "offer_tools",
        json!({ "trashing": "enforced", "organising": "soft", "downloading": "soft", "writing": "enforced", "uploading": "soft" }),
    );
}

/// A position that is not one is refused by name, and nothing changes.
#[test]
fn a_switch_position_that_does_not_exist_is_refused_and_changes_nothing() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    let said = failure(&admin.tool("offer_tools", json!({ "writing": "maybe" })));
    assert!(said.contains("`writing`"), "{said}");
    assert!(said.contains("hidden, free, soft, or enforced"), "{said}");

    let status = admin.resource(mcp::STATUS);
    assert_eq!(
        status["writing"], "enforced",
        "the default is untouched: {status}"
    );
}

/// Authorising needs an OAuth client first, and says so rather than opening a port for nothing.
///
/// The tool is on both doors, so both are asked, and the answer names the page where a person makes
/// the client: an agent on the bare door cannot set one itself.
#[test]
fn authorising_before_there_is_a_client_says_which_step_is_missing() {
    let daemon = daemon();
    let mut drive = daemon.connect();
    drive.open();
    let mut admin = daemon.door("admin");
    admin.open();

    for said in [
        failure(&drive.tool("authorise", json!({}))),
        failure(&admin.tool("authorise", json!({}))),
    ] {
        assert!(said.contains("OAuth client"), "{said}");
        assert!(
            said.contains("Desktop"),
            "it must name the kind to make: {said}"
        );
        assert!(said.contains("Cockpit"), "it must say where to go: {said}");
    }

    // Nothing was started, so the card does not claim somebody is part way through.
    let status = admin.resource(mcp::STATUS);
    assert_eq!(status["authorising"], false, "{status}");
}

/// With nothing set up, the card says so and says nothing about either secret.
///
/// The absent fields are the point. Asking the keyring before the settings name a secret would open a
/// dialog on a machine that has nothing to unlock, and a `false` for a secret that is really there
/// would send a person to replace one that works.
#[test]
fn an_unconfigured_card_says_so_without_opening_the_keyring() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    let status = admin.resource(mcp::STATUS);
    assert_eq!(status["configured"], false, "{status}");
    assert_eq!(status["client_id"], "", "{status}");
    // The card names the next thing to do, so a page always has an answer to "what now".
    assert!(
        status["next"]
            .as_str()
            .unwrap_or_default()
            .contains("Desktop app"),
        "{status}"
    );
    for absent in ["client_secret", "authorised", "keyring"] {
        assert_eq!(
            status.get(absent),
            None,
            "`{absent}` must be absent until something names it: {status}"
        );
    }
}

/// Every tool that needs Google says what a person has to do, and says it as a failed call.
///
/// A failed call is the requirement: the model reads the message and can act on it, where a transport
/// error or a hung connection tells it nothing. Each of the six is checked, because the credentials
/// are gathered in one place and a tool that reached the network another way would not be caught by
/// testing only the first one.
#[test]
fn every_drive_tool_called_before_setup_says_what_is_missing() {
    let daemon = daemon();
    let mut drive = daemon.connect();
    drive.open();

    let calls = [
        ("search_files", json!({ "query": "roof" })),
        ("read_file", json!({ "file_id": "abc" })),
        ("read_sheet", json!({ "spreadsheet_id": "abc" })),
        ("download_file", json!({ "file_id": "abc" })),
        (
            "update_cell",
            json!({ "spreadsheet_id": "abc", "cell": "A1", "value": "1" }),
        ),
        ("authorise", json!({})),
    ];
    for (name, args) in calls {
        let said = failure(&drive.tool(name, args));
        assert!(
            said.contains("no OAuth client is set up"),
            "{name} said: {said}"
        );
        assert!(
            said.contains("Cockpit"),
            "{name} must say where to go: {said}"
        );
    }
}

/// An argument the caller got wrong is answered as that, before anything tries to sign in.
///
/// Ordering is the requirement. With the query built inside the sign-in, a caller passing a kind that
/// does not exist would be told there is no account, and would go and set one up to meet the same
/// refusal again.
#[test]
fn a_bad_argument_is_refused_on_its_own_terms_and_not_as_a_missing_account() {
    let daemon = daemon();
    let mut drive = daemon.connect();
    drive.open();

    let said = failure(&drive.tool("search_files", json!({ "query": "x", "kind": "movies" })));
    assert!(said.contains("`movies`"), "{said}");
    assert!(!said.contains("no Google account"), "{said}");
}

/// The consent rule rides with the tool, because a client puts the description in front of the model
/// on every listing while the door's instructions arrive once.
#[test]
fn the_tools_that_change_something_carry_the_consent_rule_in_their_own_description() {
    let daemon = daemon();
    let mut drive = daemon.connect();
    drive.open();
    let mut admin = daemon.door("admin");
    admin.open();

    let described = |conn: &mut Conn, wanted: &str| {
        conn.list_all("tools/list", "tools")
            .iter()
            .find(|tool| tool["name"] == wanted)
            .unwrap_or_else(|| panic!("no tool called {wanted}"))
            .clone()
    };

    for (conn, name) in [(&mut drive, "update_cell"), (&mut admin, "forget")] {
        let tool = described(conn, name);
        let text = tool["description"].as_str().expect("a description");
        assert!(text.contains("said yes"), "{name}: {text}");
        assert!(text.contains("not a yes"), "{name}: {text}");
    }

    // The read tools carry no such rule, so the one on the writes still means something.
    let read = described(&mut drive, "read_file");
    assert!(
        !read["description"]
            .as_str()
            .expect("a description")
            .contains("said yes"),
        "a read must not ask permission: {read}"
    );
}

/// `forget` deletes two secrets that cannot be recovered, so the client is told to put every call to
/// the person. `Tool::confirming` is the half a client enforces, where the description is the half a
/// model reads.
#[test]
fn forgetting_the_account_is_marked_for_the_client_to_confirm() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    let tools = admin.list_all("tools/list", "tools");
    let forget = tools
        .iter()
        .find(|tool| tool["name"] == "forget")
        .expect("forget");
    assert_eq!(
        forget["_meta"]["anthropic/requiresUserInteraction"], true,
        "{forget}"
    );
    assert_eq!(forget["annotations"]["destructiveHint"], true, "{forget}");

    // A read on the same door is not marked, so the marker is a statement about `forget` and not
    // something every tool here carries.
    let test = tools
        .iter()
        .find(|tool| tool["name"] == "test_connection")
        .expect("test_connection");
    assert_eq!(test["_meta"].get("anthropic/requiresUserInteraction"), None);
}

/// Each door tells a connecting model what that door is for. One text for the whole backend would send
/// a page at the admin door off to search files it cannot reach from there.
#[test]
fn each_door_says_what_it_is_for_when_a_client_connects() {
    let daemon = daemon();
    let mut drive = daemon.connect();
    drive.open();
    let mut admin = daemon.door("admin");
    admin.open();

    let on_drive = drive.instructions().expect("the drive door instructs");
    let on_admin = admin.instructions().expect("the admin door instructs");

    assert!(on_drive.contains("search_files"), "{on_drive}");
    assert!(
        on_drive.contains("wall clock"),
        "the door must say what a time looks like: {on_drive}"
    );
    assert!(on_admin.contains("test_connection"), "{on_admin}");
    assert!(
        !on_admin.contains("search_files"),
        "the admin door must not send a client to a tool it does not have: {on_admin}"
    );
}
