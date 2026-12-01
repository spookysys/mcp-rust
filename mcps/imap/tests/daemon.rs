//! Integration tests for the mail backend, each driving the real binary over a real socket.
//!
//! No test here reaches a mail server. What is tested is everything up to the moment a connection
//! would be opened: which tools each door offers, what the status card says without a network, how the
//! account settings behave, and that the guards on the destructive tools hold. The protocol work
//! either side of that - IMAP responses, MIME, SMTP - is tested in the unit tests against captured
//! server answers.
//!
//! The daemon keeps its accounts under `$XDG_CONFIG_HOME`, so this binary points that at a directory of
//! its own before starting anything. Otherwise a test run would rewrite the developer's real mail
//! accounts.

use std::sync::{Mutex, MutexGuard, Once};

use mcp::json;
use mcp::testing::{Conn, Daemon};

/// A daemon, and the lock that makes this test the only one running.
///
/// Every daemon here reads and writes the same accounts file, because the accounts live under
/// `$XDG_CONFIG_HOME` and that is one directory per process, not one per test. Two tests running at
/// once would then see each other's accounts. Holding one lock for the whole of each test makes them
/// run one at a time, and each test leaves the accounts as it found them, so the order does not matter
/// either.
///
/// The same lock is what makes setting `XDG_CONFIG_HOME` safe. A child inherits this process's
/// environment, so the variable has to be set here rather than passed in; `Command::spawn` reads that
/// environment, so no spawn may run while it is being written.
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
        let settings = mcp::testing::run_dir(env!("CARGO_TARGET_TMPDIR"), "imap-tests");
        let _ = std::fs::remove_dir_all(&settings);
        // SAFETY: the lock above means no other thread of this binary is running a test, so none is
        // spawning a process or reading the environment. `Once` means this runs exactly once.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &settings) };
    });
    Alone {
        daemon: Daemon::start(env!("CARGO_BIN_EXE_imapd"), "imap"),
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

/// `cargo xtask install` writes every unit from this list, so it is the one place a door is named.
#[test]
fn the_daemon_reports_the_doors_it_declares_and_serves_none() {
    let dir = std::env::temp_dir().join(format!("mcp-imap-doors-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp runtime dir");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_imapd"))
        .env("XDG_RUNTIME_DIR", &dir)
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_PID")
        .arg("--doors")
        .output()
        .expect("the daemon runs");
    assert!(out.status.success(), "{out:?}");
    assert!(
        !dir.join("mcp-imap.sock").exists(),
        "--doors bound a socket instead of only reporting"
    );
    let _ = std::fs::remove_dir_all(&dir);

    let said = String::from_utf8_lossy(&out.stdout);
    let doors: Vec<Vec<&str>> = said
        .lines()
        .map(|line| line.split('\t').collect())
        .collect();
    assert_eq!(doors.len(), 2, "imap declares two doors: {said}");
    assert_eq!(doors[0][0..2], ["main", "mcp-imap"], "{said}");
    assert_eq!(doors[1][0..2], ["admin", "mcp-imap-admin"], "{said}");
}

/// The switches on the admin door take the risky tools off the mail door. A tool that is not offered
/// answers like one that never existed, the mail door hears `list_changed` unasked, and the status
/// reports the switches under the names `offer_tools` takes.
#[test]
fn a_switch_takes_the_risky_tools_off_the_mail_door_and_puts_them_back() {
    let daemon = daemon();
    let mut mail = daemon.connect();
    mail.open();
    let mut admin = daemon.door("admin");
    admin.open();
    // The newer protocol asks for list notifications by name; the older era has nothing to ask.
    #[cfg(feature = "modern")]
    mail.wants_list_changes();

    // The mail door's list is asked for, so it may announce a change; the admin door's is fixed.
    assert_eq!(mail.capabilities()["tools"]["listChanged"], true);
    assert_eq!(admin.capabilities()["tools"].get("listChanged"), None);

    // A fresh daemon offers everything, with the switches at `enforced`.
    let before = tool_names(&mut mail);
    for tool in ["send", "reply", "forward", "delete", "move"] {
        assert!(before.contains(&tool.to_owned()), "{before:?}");
    }
    assert_eq!(admin.resource(mcp::STATUS)["sending"], "enforced");

    admin.text("offer_tools", json!({ "sending": "hidden" }));

    let left = tool_names(&mut mail);
    for gone in ["send", "reply", "forward"] {
        assert!(!left.contains(&gone.to_owned()), "`{gone}` is still listed");
    }
    // `filing` and `deleting` were not given, so their tools stay, and a draft sends nothing, so it
    // always stays.
    for kept in ["delete", "move", "save_draft"] {
        assert!(
            left.contains(&kept.to_owned()),
            "`{kept}` went too: {left:?}"
        );
    }
    let refused = mail.tool("send", json!({ "subject": "x" }));
    assert!(
        refused.get("result").is_none(),
        "a tool off the list ran: {refused}"
    );

    // The mail door was told, unasked. Nothing in imap announces this; the lib noticed.
    assert_eq!(mail.seen("notifications/tools/list_changed").len(), 1);
    let status = admin.resource(mcp::STATUS);
    assert_eq!(status["sending"], "hidden", "{status}");
    assert_eq!(status["filing"], "soft", "{status}");
    assert_eq!(status["deleting"], "enforced", "{status}");

    // A value that is not a position changes nothing, and the answer names the field.
    let refused = admin.text("offer_tools", json!({ "sending": "maybe" }));
    assert!(refused.contains("sending"), "{refused}");
    assert_eq!(admin.resource(mcp::STATUS)["sending"], "hidden");

    // Put them back, for the next test and because that is the other half of the feature.
    admin.text("offer_tools", json!({ "sending": "enforced" }));
    assert_eq!(tool_names(&mut mail).len(), before.len());
}

/// The risky tools carry the marker that makes a client put every call to the person, until the
/// person moves a switch from `enforced` to `soft`. The marker rides in `_meta`.
#[test]
fn the_consent_switch_puts_the_ask_marker_on_and_takes_it_off() {
    let daemon = daemon();
    let mut mail = daemon.connect();
    mail.open();
    let mut admin = daemon.door("admin");
    admin.open();
    let confirming = |conn: &mut Conn, name: &str| {
        conn.list_all("tools/list", "tools")
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not listed"))["_meta"]["anthropic/requiresUserInteraction"]
            == true
    };
    // A fresh daemon marks what sends or deletes. A move asks in words only, and nothing that only
    // reads or drafts is marked.
    for asks in ["send", "reply", "forward", "delete"] {
        assert!(confirming(&mut mail, asks), "{asks} does not ask");
    }
    for free in ["move", "read", "search", "save_draft"] {
        assert!(!confirming(&mut mail, free), "{free} asks");
    }

    admin.text("offer_tools", json!({ "sending": "soft" }));
    assert!(!confirming(&mut mail, "send"), "send still asks");
    assert!(confirming(&mut mail, "delete"), "delete stopped asking");

    admin.text("offer_tools", json!({ "sending": "enforced" }));
    assert!(confirming(&mut mail, "send"), "send does not ask again");
}

/// The consent wording follows the switch. In `soft` and `enforced` the tool's description and the
/// door's instructions tell the agent to show the message and get one yes. In `free` neither says
/// so, and the marker is absent. A client reads the instructions when it connects, so each position
/// is read on a new connection.
#[test]
fn the_consent_wording_is_there_only_while_the_switch_asks() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();
    let listed = |name: &str| {
        let mut mail = daemon.connect();
        mail.open();
        let tool = mail
            .list_all("tools/list", "tools")
            .into_iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not listed"));
        let instructions = mail.instructions().expect("instructions").to_owned();
        (tool, instructions)
    };
    let description = |tool: &mcp::Value| tool["description"].as_str().unwrap_or("").to_owned();

    for asking in ["soft", "enforced"] {
        admin.text(
            "offer_tools",
            json!({ "sending": asking, "filing": asking, "deleting": asking }),
        );
        for sending in ["send", "reply", "forward"] {
            let (tool, _) = listed(sending);
            let text = description(&tool);
            assert!(text.contains("clear yes to that shown message"), "{text}");
            assert!(text.contains("recipients"), "{text}");
            assert!(text.contains("dictated"), "{text}");
            assert!(text.contains("blanket consent"), "{text}");
            assert!(!text.contains("twice"), "{text}");
            assert!(!text.contains("second"), "{text}");
        }
        let (delete, instructions) = listed("delete");
        assert!(
            description(&delete).contains("said yes to this exact action"),
            "{delete}"
        );
        assert!(
            instructions.contains("clear yes to that shown message"),
            "{instructions}"
        );
        assert!(!instructions.contains("second"), "{instructions}");
    }

    admin.text(
        "offer_tools",
        json!({ "sending": "free", "filing": "free", "deleting": "free" }),
    );
    assert_eq!(admin.resource(mcp::STATUS)["sending"], "free");
    for free in ["send", "reply", "forward", "delete", "move"] {
        let (tool, instructions) = listed(free);
        let text = description(&tool);
        assert!(!text.contains("yes"), "{free} still asks: {text}");
        assert!(
            tool["_meta"]
                .get("anthropic/requiresUserInteraction")
                .is_none(),
            "{free} is still marked: {tool}"
        );
        assert!(
            !instructions.contains("clear yes"),
            "the door still asks: {instructions}"
        );
        // These two sentences are not about one switch, so they stay.
        assert!(
            instructions.contains("do not rephrase it and ask again"),
            "{instructions}"
        );
        assert!(
            instructions.contains("Do not reach this daemon by any other route"),
            "{instructions}"
        );
    }

    // The sweeps on the admin door have no switch, so they always ask.
    let sweep = admin
        .list_all("tools/list", "tools")
        .into_iter()
        .find(|tool| tool["name"] == "delete_spam")
        .expect("delete_spam");
    assert!(
        description(&sweep).contains("said yes to this exact action"),
        "{sweep}"
    );

    // A settings file from before the names changed still says what the person chose.
    for (old, new) in [("off", "hidden"), ("ask", "enforced"), ("on", "soft")] {
        admin.text("offer_tools", json!({ "sending": old }));
        assert_eq!(admin.resource(mcp::STATUS)["sending"], new);
    }
    admin.text(
        "offer_tools",
        json!({ "sending": "enforced", "filing": "soft", "deleting": "enforced" }),
    );
}

/// The split that makes the two doors worth having: an agent reading mail cannot change where the
/// daemon signs in, and cannot empty a folder with one call.
#[test]
fn the_mail_door_cannot_configure_the_account_or_sweep_a_folder() {
    let daemon = daemon();

    let mut agent = daemon.connect();
    agent.open();
    let mail = tool_names(&mut agent);

    let mut admin = daemon.door("admin");
    admin.open();
    let settings = tool_names(&mut admin);

    for kept_away in ["add_account", "update_account", "remove_account"] {
        assert!(
            !mail.contains(&kept_away.to_owned()),
            "`{kept_away}` is on the mail door"
        );
        assert!(
            settings.contains(&kept_away.to_owned()),
            "`{kept_away}` is on neither door"
        );
    }
    for sweep in ["delete_spam", "delete_by_domain", "delete_by_search"] {
        assert!(
            !mail.contains(&sweep.to_owned()),
            "the sweep `{sweep}` is on the mail door"
        );
    }
    for mail_tool in ["search", "read", "send", "reply", "delete", "check_spam"] {
        assert!(
            mail.contains(&mail_tool.to_owned()),
            "`{mail_tool}` is not on the mail door"
        );
        assert!(
            !settings.contains(&mail_tool.to_owned()),
            "`{mail_tool}` is on the admin door too"
        );
    }
}

/// `list_accounts` is on both doors on purpose, and the two answer differently: an agent needs to know
/// which accounts exist to name one, and has no business knowing the rest.
#[test]
fn both_doors_list_accounts_and_only_the_admin_one_shows_the_settings() {
    let daemon = daemon();

    let mut agent = daemon.connect();
    agent.open();
    let seen_by_agent = agent.tool("list_accounts", json!({}));
    let agent_schema = agent
        .list_all("tools/list", "tools")
        .into_iter()
        .find(|tool| tool["name"] == "list_accounts")
        .expect("the tool");

    let mut admin = daemon.door("admin");
    admin.open();
    let seen_by_admin = admin.tool("list_accounts", json!({}));

    assert_eq!(seen_by_agent["result"]["isError"], false, "{seen_by_agent}");
    assert_eq!(seen_by_admin["result"]["isError"], false, "{seen_by_admin}");

    // The agent's answer carries only what it needs to name an account. The admin's carries the
    // settings, which is the difference worth having two of them for.
    let agent_fields = seen_by_agent["result"]["structuredContent"]["accounts"].clone();
    assert!(agent_fields.is_array(), "{seen_by_agent}");
    assert_eq!(
        seen_by_admin["result"]["structuredContent"]["accounts"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );

    let description = agent_schema["description"].as_str().unwrap_or_default();
    assert!(description.contains("account"), "{description}");
}

/// The status card is read on every page load and subscribed to. It must answer from the settings
/// alone: a status that signed in would make a mail server that is down into a page that hangs.
#[test]
fn the_status_card_answers_without_a_mail_server() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    let status = admin.resource(mcp::STATUS);
    assert_eq!(status["name"], "imap");
    assert!(status["accounts"].is_array(), "{status}");
}

/// A whole install: nothing set up, an account added, changed, and removed again. One test rather than
/// four, because they share one settings file and the order is the point. It ends with the accounts
/// empty, which is what every other test in this file expects to find.
#[test]
fn an_account_is_added_changed_and_removed() {
    let daemon = daemon();

    // The first thing a new install does. The answer has to say where to go.
    let mut agent = daemon.connect();
    agent.open();
    let said = agent.text("list_folders", json!({}));
    assert!(
        said.contains("Cockpit"),
        "the message must point at the page: {said}"
    );
    assert!(said.contains("no mail account"), "{said}");

    let mut admin = daemon.door("admin");
    admin.open();
    admin.watch(&[mcp::STATUS]);

    let added = admin.tool(
        "add_account",
        json!({ "name": "Work", "host": "imap.example.org", "user": "me@example.org" }),
    );
    assert_eq!(added["result"]["isError"], false, "{added}");
    let settings = &added["result"]["structuredContent"]["settings"];
    let id = settings["account"].as_str().expect("an id").to_owned();
    // The submission host is guessed from the reading one, which is right at nearly every provider.
    assert_eq!(settings["smtp_host"], "smtp.example.org");
    assert_eq!(settings["smtp_port"], 587);
    assert_eq!(settings["host"], "imap.example.org");
    assert_eq!(settings["port"], 993);
    assert_eq!(
        settings["password"], false,
        "a new account has no password yet"
    );

    // A second account by the same name would be ambiguous everywhere a name is accepted.
    let twice = admin.tool(
        "add_account",
        json!({ "name": "Work", "host": "imap.other.org", "user": "me@other.org" }),
    );
    assert_eq!(twice["result"]["isError"], true, "{twice}");

    let status = admin.resource(mcp::STATUS);
    assert_eq!(
        status["accounts"].as_array().map(Vec::len),
        Some(1),
        "{status}"
    );

    // The mail door now gets past "no account" and stops at "no password", which is the next thing
    // for a person to do.
    let said = agent.text("list_folders", json!({}));
    assert!(said.contains("password"), "{said}");
    assert!(said.contains("Work"), "it must name the account: {said}");

    // Changing one field leaves the others alone.
    let changed = admin.tool(
        "update_account",
        json!({ "account": &id, "smtp_port": 465 }),
    );
    let settings = &changed["result"]["structuredContent"]["settings"];
    assert_eq!(settings["smtp_port"], 465);
    assert_eq!(settings["port"], 993, "the reading side was not touched");
    assert_eq!(settings["name"], "Work");

    // A port that is not a port is refused rather than stored.
    let refused = admin.tool("update_account", json!({ "account": &id, "port": 99999 }));
    assert_eq!(refused["result"]["isError"], true, "{refused}");

    admin.text("remove_account", json!({ "account": &id }));
    let status = admin.resource(mcp::STATUS);
    assert_eq!(
        status["accounts"].as_array().map(Vec::len),
        Some(0),
        "{status}"
    );

    // Adding, changing and removing each told the page. The two refused calls did not.
    let updates = admin.seen("notifications/resources/updated");
    assert_eq!(
        updates.len(),
        3,
        "the page was told {} times",
        updates.len()
    );
}

/// A sweep with no rule would match and delete a whole folder, and there is nothing to read back
/// afterwards to find out what was in it.
#[test]
fn a_bulk_delete_with_no_rule_is_refused() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    let said = admin.text("delete_by_search", json!({ "folder": "INBOX" }));
    assert!(said.contains("refusing"), "{said}");
    assert!(said.contains("whole folder"), "it must say why: {said}");
}

/// The guard the sweeps rest on. This checks the schema says so, since running one needs a server.
#[test]
fn every_sweep_previews_by_default_and_says_so_in_its_schema() {
    let daemon = daemon();
    let mut admin = daemon.door("admin");
    admin.open();

    let tools = admin.list_all("tools/list", "tools");
    for name in ["delete_spam", "delete_by_domain", "delete_by_search"] {
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("`{name}` is not on the admin door"));

        let described = tool["description"].as_str().unwrap_or_default();
        assert!(
            described.contains("preview: false"),
            "`{name}`: {described}"
        );

        let preview = &tool["inputSchema"]["properties"]["preview"];
        assert_eq!(preview["type"], "boolean", "`{name}` has no preview switch");
        // `preview` is never required: leaving it out has to be the safe answer, not an error.
        let required = tool["inputSchema"]["required"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            !required.iter().any(|field| field == "preview"),
            "`{name}` requires `preview`"
        );
    }
}

/// A message number of zero belongs to no message, and an empty list names none. Both are the shape
/// of a caller that lost track of what it was holding, and both must fail before anything is sent.
#[test]
fn a_message_number_that_names_no_message_is_refused() {
    let daemon = daemon();
    let mut agent = daemon.connect();
    agent.open();

    for bad in [json!(0), json!([1, 0]), json!([])] {
        let reply = agent.tool("flags", json!({ "uid": bad, "add": ["\\Seen"] }));
        assert_eq!(
            reply["result"]["isError"], true,
            "{bad} was accepted: {reply}"
        );
    }
    // And a flag change that changes nothing says so rather than doing a round trip for nothing.
    let said = agent.text("flags", json!({ "uid": 1 }));
    assert!(said.contains("add or remove"), "{said}");
}

/// A date argument that is not a date is refused with a message naming the field.
#[test]
fn a_date_that_is_not_a_date_names_the_field_it_came_from() {
    let daemon = daemon();
    let mut agent = daemon.connect();
    agent.open();

    let said = agent.text("search", json!({ "since": "last tuesday" }));
    assert!(said.contains("since"), "{said}");
    assert!(
        said.contains("2026-08-21"),
        "it must show the shape wanted: {said}"
    );
}

/// A draft can answer a message or pass one on, and its schema says how. The two are exclusive, and
/// a call that asks for both is refused naming both fields, before any account is looked up.
#[test]
fn a_draft_answers_a_message_or_passes_it_on_and_never_both() {
    let daemon = daemon();
    let mut agent = daemon.connect();
    agent.open();

    let tools = agent.list_all("tools/list", "tools");
    let schema = &tools
        .iter()
        .find(|tool| tool["name"] == "save_draft")
        .expect("`save_draft` is not listed")["inputSchema"];
    for field in ["reply_to", "forward", "all", "folder", "keep_in"] {
        assert!(
            schema["properties"].get(field).is_some(),
            "`{field}` is not in the schema"
        );
    }

    let said = agent.text("save_draft", json!({ "reply_to": 1, "forward": 2 }));
    assert!(
        said.contains("`reply_to`") && said.contains("`forward`"),
        "{said}"
    );
    // A message number that is not a number is refused by name too.
    let said = agent.text("save_draft", json!({ "reply_to": "the last one" }));
    assert!(said.contains("`reply_to`"), "{said}");
}

/// Every tool that writes a message can attach files from this machine, by path.
#[test]
fn every_tool_that_writes_a_message_takes_attachments() {
    let daemon = daemon();
    let mut agent = daemon.connect();
    agent.open();

    let tools = agent.list_all("tools/list", "tools");
    for name in ["send", "reply", "forward", "save_draft"] {
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("`{name}` is not listed"));
        assert!(
            tool["inputSchema"]["properties"]
                .get("attachments")
                .is_some(),
            "`{name}` takes no `attachments`"
        );
    }
}

/// Every tool that reaches a mail server says so in its hints, and the ones that only read say that
/// too. A client uses this to decide what to confirm with a person first.
#[test]
fn the_hints_match_what_each_tool_does() {
    let daemon = daemon();
    let mut agent = daemon.connect();
    agent.open();

    let tools = agent.list_all("tools/list", "tools");
    let hints_of = |name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("no `{name}`"))["annotations"]
            .clone()
    };

    for reader in ["search", "read", "latest", "list_folders", "check_spam"] {
        assert_eq!(
            hints_of(reader)["readOnlyHint"],
            true,
            "`{reader}` is marked as writing"
        );
    }
    for writer in ["send", "reply", "move", "delete", "flags"] {
        assert_eq!(
            hints_of(writer)["readOnlyHint"],
            false,
            "`{writer}` is marked as read-only"
        );
    }
    assert_eq!(hints_of("delete")["destructiveHint"], true);
    assert_eq!(
        hints_of("send")["openWorldHint"],
        true,
        "sending reaches off this machine"
    );
    // Listing the accounts is the one tool here that needs no network at all.
    assert_eq!(hints_of("list_accounts")["openWorldHint"], false);
}

#[test]
fn the_daemon_names_itself() {
    let daemon = daemon();
    let mut agent = daemon.connect();
    let named = agent.open();
    assert_eq!(named["name"], "imap", "{named}");
}

/// Each door says what it is for, and says something true of itself.
#[test]
fn each_door_tells_a_client_about_itself_and_not_about_the_other() {
    let daemon = daemon();

    let mut agent = daemon.connect();
    agent.open();
    let mut admin = daemon.door("admin");
    admin.open();

    let on_mail = agent
        .instructions()
        .expect("the mail door says what it is for");
    let on_admin = admin
        .instructions()
        .expect("the admin door says what it is for");
    assert_ne!(on_mail, on_admin);

    // Each names a tool it has, and neither sends a client after one it has not.
    assert!(on_mail.contains("list_folders"), "{on_mail}");
    assert!(
        !on_admin.contains("list_folders"),
        "the admin door has no list_folders: {on_admin}"
    );
    assert!(on_admin.contains("add_account"), "{on_admin}");
    assert!(
        !on_mail.contains("add_account"),
        "the mail door has no add_account: {on_mail}"
    );

    // The two warnings each audience needs, on the door where it applies.
    assert!(on_mail.contains("does not mark it read"), "{on_mail}");
    assert!(on_admin.contains("preview: false"), "{on_admin}");
}

/// The clock, on the one tool that needs no server. A caller asked for "since yesterday" would
/// otherwise have to guess both today's date and the zone this machine keeps.
#[test]
fn the_first_call_reports_the_clock_and_the_zone() {
    let daemon = daemon();
    let mut agent = daemon.connect();
    agent.open();

    let reply = agent.tool("list_accounts", json!({}));
    let answer = &reply["result"]["structuredContent"];

    let zone = answer["timezone"]
        .as_str()
        .unwrap_or_else(|| panic!("no timezone: {reply}"));
    assert!(!zone.is_empty(), "{reply}");

    // The clock is a wall clock carrying its offset, which is the shape every time here uses.
    let now = answer["now"]
        .as_str()
        .unwrap_or_else(|| panic!("no now: {reply}"));
    assert!(now.len() >= 25, "`{now}` is not a timestamp with an offset");
    let offset = &now[19..];
    assert!(
        (offset.starts_with('+') || offset.starts_with('-')) && offset.contains(':'),
        "`{now}` carries no offset, so it names no instant"
    );
}

/// The slash commands belong to the person reading mail, so they are on the mail door and nowhere
/// else. A person at the admin door is setting up an account, not triaging.
#[test]
fn the_mail_door_offers_the_slash_commands_and_the_admin_door_offers_none() {
    let daemon = daemon();

    let mut agent = daemon.connect();
    agent.open();
    let mut names: Vec<String> = agent
        .list_all("prompts/list", "prompts")
        .iter()
        .filter_map(|prompt| prompt["name"].as_str().map(str::to_owned))
        .collect();
    names.sort();
    assert_eq!(names, ["draft_reply", "triage", "waiting_on"]);

    let mut admin = daemon.door("admin");
    admin.open();
    assert!(
        admin.list_all("prompts/list", "prompts").is_empty(),
        "the admin door offers a slash command"
    );
}

/// The rule the whole prompt exists to carry: it tells the model to write the answer and to send
/// nothing until the person says yes to the message as shown. A reply drafted from this prompt must
/// never go out on its own.
#[test]
fn the_reply_prompt_tells_the_model_to_draft_and_never_to_send() {
    let daemon = daemon();
    let mut agent = daemon.connect();
    agent.open();

    let reply = agent.prompt("draft_reply", json!({ "message": "<a9@example.org>" }));
    let text = reply["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no prompt text: {reply}"));

    assert!(text.contains("Do not call `send`"), "{text}");
    assert!(
        text.contains("yes to the message as you showed it"),
        "{text}"
    );
    // The safe alternative is named, so the model has somewhere to put the draft.
    assert!(text.contains("`save_draft`"), "{text}");
}

/// A required argument is refused before the render function runs, because a prompt is built for a
/// person and there is no model waiting to read an error and recover.
#[test]
fn the_reply_prompt_refuses_without_a_message_to_answer() {
    let daemon = daemon();
    let mut agent = daemon.connect();
    agent.open();

    let reply = agent.prompt("draft_reply", json!({}));
    assert!(
        reply["error"].is_object() || reply["result"]["isError"].as_bool() == Some(true),
        "a prompt with no `message` was rendered anyway: {reply}"
    );
}

/// The prompt carries the clock, so a model reading it never has to guess what "yesterday" means. A
/// wall clock with its offset is the one time form every tool here uses.
#[test]
fn a_prompt_carries_this_machines_clock_and_the_folder_it_was_given() {
    let daemon = daemon();
    let mut agent = daemon.connect();
    agent.open();

    let reply = agent.prompt("triage", json!({ "folder": "Archive/2026" }));
    let text = reply["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no prompt text: {reply}"));

    assert!(text.contains("Archive/2026"), "{text}");
    let clock = text
        .split_once("It is ")
        .and_then(|(_, rest)| rest.split_once(" here"))
        .map(|(stamp, _)| stamp)
        .unwrap_or_else(|| panic!("no clock in {text}"));
    let offset = &clock[19..];
    assert!(
        (offset.starts_with('+') || offset.starts_with('-')) && offset.contains(':'),
        "`{clock}` carries no offset, so it names no instant"
    );
}

/// Completion answers from this machine and never from a mail server. An account name is in the
/// settings file, so it costs a file read; a folder name is only on the server, and offering one
/// would be a round trip on every keystroke.
#[test]
fn completing_an_argument_never_reaches_a_mail_server() {
    let daemon = daemon();
    let mut agent = daemon.connect();
    agent.open();

    let reference = json!({ "type": "ref/prompt", "name": "triage" });
    assert!(
        agent
            .suggestions(reference.clone(), "folder", "In")
            .is_empty(),
        "a folder name was offered, which only the server knows"
    );
    // With no account set up there is nothing to offer, but the call still answers a list rather than
    // failing, which is what a client expects.
    agent.suggestions(reference, "account", "");
}
