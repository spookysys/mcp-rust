//! A Chrome window this machine owns, driven over the DevTools Protocol.
//!
//! One browser per user, started on the first tool call and closed with the daemon. Every agent that
//! dials this daemon drives the same window, which is what makes a login done once stay done: a person
//! signs into a site in that window, and the agent that comes along afterwards is already signed in.
//! It is also the thing to keep in mind about everything on the page door. This browser acts as the
//! person, with their sessions and their cookies, so a click here is a click they made.
//!
//! Beside the browser, any number of desktop apps built on Chromium: an Electron app such as JLCONE,
//! or a CEF app such as Spotify. A person names one on the admin door, an agent starts it by name, and
//! each of its windows is then a tab like any other. The browser is the one program every agent
//! shares and opens tabs in; an app is started for what it is and driven as it comes.
//!
//! Two doors. The bare `mcp-bowser.sock` serves the page: reading it, and, unless a person has
//! switched that off, acting on it. `mcp-bowser-admin.sock` serves the programs themselves: which
//! browser, which profile, whether it shows a window, which apps, and which of the acting tools are
//! offered, and how.
//!
//! ```text
//! agent  --> ncat -U          --> mcp-bowser.sock       --> the page
//! person --> the Cockpit page --> mcp-bowser-admin.sock --> the browser
//! ```
//!
//! There is no Playwright here, and the reason is that there did not need to be. Playwright is a Node
//! library that speaks this protocol; the protocol is JSON over a WebSocket, which this workspace
//! speaks already. What Playwright gives that had to be written is in two files: [`snapshot`] turns
//! Chrome's accessibility tree into a short list with a handle on each thing, and [`act`] waits for an
//! element to be ready before it clicks. Those two are the value; the rest was transport.

mod act;
mod cdp;
mod chrome;
mod config;
mod offered;
mod sha1;
mod snapshot;
mod tools;
mod ws;

use mcp::{Door, Hints, Mcp, Tool, Value, json};

/// The rule a tool carries when its action can send, post, buy, or delete, as the last paragraph of
/// its description. The tools that click, type, press keys, answer dialogs, upload, and run scripts
/// carry it. The tools that only open a page, move the pointer, or manage tabs do not.
///
/// It goes with the tool because a client puts the description in front of the model on every
/// `tools/list`. The model meets the rule at each listing, so a long conversation cannot drift away
/// from it. The page door says it again in its instructions. On the page door, both appear only
/// while the tool's switch is `soft` or `enforced`.
///
/// One yes, to the action as shown, and only for an action that reaches another person or removes
/// something. The browser is signed into whatever the person is signed into, so a button on a page
/// can send a message, place an order, or delete an account, and none of it can be taken back. A
/// question before each click is one that people learn to click past.
const ASK_FIRST: &str = "This browser is signed in as the person, so this acts as them and may \
    reach other people. If this action sends, posts, buys, or deletes anything, first show the \
    person exactly what it will send, post, buy, or delete, and where. Do this also when the person \
    dictated the text, because dictation can change words. Act only after a clear yes to what you \
    showed. \"ok\" or no objection is not a yes, and a yes to one action is not a yes to the next. \
    The exception is explicit blanket consent to act without showing, such as \"work autonomously \
    and post without asking me\". Then keep to the scope the person named, and report afterwards \
    exactly what you did. A general go-ahead such as \"handle it\" is not blanket consent. An \
    action that reaches nobody and removes nothing needs no yes. If they say no, do not rephrase it \
    and ask again.";

/// One switch of `offer_tools`: a position, with the person-facing name of each beside its value.
fn switch_arg(order: u32, description: &str) -> Value {
    json!({
        "type": "string",
        "description": description,
        "order": order,
        "oneOf": [
            { "const": "hidden", "title": "Disabled" },
            { "const": "free", "title": "Enabled, no consent" },
            { "const": "soft", "title": "Enabled, soft consent" },
            { "const": "enforced", "title": "Enabled, enforced consent" },
        ],
    })
}

/// The `tab` argument every tool on the page door takes.
fn tab_arg() -> Value {
    json!({
        "type": "string",
        "description": "Which tab: the name you gave it when `tabs` opened it, or the id `tabs` \
                        lists. Leave it out only while the browser has one tab; with several open, \
                        a call that names none is refused rather than guessed.",
    })
}

/// The `ref` argument every tool that acts on one element takes.
fn ref_arg() -> Value {
    json!({
        "type": "string",
        "description": "The element's handle from the last snapshot, such as `e7`. Handles come from \
                        `snapshot` and last as long as the page does.",
    })
}

// ---- reading a page -------------------------------------------------------------------------------

const READS: &[Tool] = &[
    Tool::new(
        "snapshot",
        "The page as a list of what is on it, each thing with a handle. Start here: every tool that \
         clicks or types needs a handle from this, and it is also what to read instead of a \
         screenshot, because a picture cannot be clicked.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "depth": { "type": "integer", "description": "Stop this many levels down. Leave it out for the whole page; use it on a page too long to read." },
                },
            })
        },
        tools::snapshot,
    )
    .titled("What is on the page")
    .doing(Hints::READS),
    Tool::new(
        "find",
        "The lines of the snapshot whose text matches, with their handles. Use it on a long page \
         when you know what you are looking for, instead of reading the whole snapshot.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "text": { "type": "string", "description": "What to look for. Case is ignored." },
                },
                "required": ["text"],
            })
        },
        tools::find,
    )
    .titled("Find something on the page")
    .doing(Hints::READS),
    Tool::new(
        "console_messages",
        "What the page printed, and what Chrome printed about the page. This is where a script that \
         failed says so. The records start again at each page.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "level": {
                        "type": "string",
                        "description": "`problems` for errors and warnings only, `all` for everything, or one level such as `log`. Default all.",
                    },
                },
            })
        },
        tools::console_messages,
    )
    .titled("What the page printed")
    .doing(Hints::READS),
    Tool::new(
        "network_requests",
        "What the page asked for over the network, with the status of each. This is where a missing \
         file or a refused API call shows up. The records start again at each page.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "url": { "type": "string", "description": "Only requests whose address contains this." },
                    "problems_only": { "type": "boolean", "description": "Only the ones that failed or answered 400 and up." },
                },
            })
        },
        tools::network_requests,
    )
    .titled("What the page asked for")
    .doing(Hints::READS),
    Tool::new(
        "screenshot",
        "A picture of the page, written to disk. The answer is the path; the image itself does not \
         come back, because it is large and a model cannot act on it. Use `snapshot` to work out what \
         to click, and this when somebody wants to see the page.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "full_page": { "type": "boolean", "description": "The whole scrollable page rather than what is on screen. Default false." },
                    "directory": { "type": "string", "description": "Where to put it. Default the cache directory for this daemon." },
                },
            })
        },
        tools::screenshot,
    )
    .titled("Take a screenshot")
    .doing(Hints::READS),
    Tool::new(
        "wait_for",
        "Wait for the page to say something, or to stop saying it, then answer with the page. Use it \
         after an action that starts something slow. With neither text given it simply waits.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "text": { "type": "string", "description": "Wait until this appears on the page." },
                    "text_gone": { "type": "string", "description": "Wait until this is no longer on the page." },
                    "seconds": { "type": "number", "description": "How long to wait at most. Default 10, most 120." },
                },
            })
        },
        tools::wait_for,
    )
    .titled("Wait for the page")
    .doing(Hints::READS),
];

/// Handing the browser to the person, which both doors serve.
///
/// On the admin door because it is about the browser rather than about a page. On the page door too,
/// and that is the one worth explaining: the agent is who finds out that a site will not let it in, so
/// the tool has to be within reach at that moment. Telling a person to go and find a button in Cockpit
/// instead would be a worse answer to a problem the agent is holding.
///
/// It grants an agent nothing. Every other tool here does something to a page; this one closes the
/// browser the agent was driving and gives the profile to a person. The only thing it can do is hand
/// control over, which is why it is safe on a door where `offer_tools` has taken everything else
/// away: a read-only agent meets a login wall exactly as often.
const SIGN_IN: Tool = Tool::new(
    "sign_in",
    "Open a plain browser window on this daemon's profile so the person can sign into a site by \
     hand. Nothing is attached to it: no debugging port, no automation, so a site that refuses \
     automated browsers - Google refuses its own sign-in page to one - sees an ordinary browser. \
     Call this when a site will not let you in. Tell the person what you are stuck on first, because \
     they have to be at the keyboard for it to be any use. While that window is open every tool \
     that needs the browser answers that the profile is busy, and the apps work as usual. When the \
     person closes the window, the session they made is in the profile and you carry on already \
     signed in.",
    || {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "Where to open the window, such as the sign-in page you are stuck at. Default a blank page." },
            },
        })
    },
    tools::sign_in,
)
.titled("Let the person sign in")
.doing(Hints::WRITES);

// ---- acting on a page -----------------------------------------------------------------------------

const ACTS: &[Tool] = &[
    Tool::new(
        "navigate",
        "Open a page. A bare address such as example.org is read as https. The answer is the \
         page that loaded.",
        || {
            json!({
                "type": "object",
                "properties": { "tab": tab_arg(), "url": { "type": "string", "description": "Where to go." } },
                "required": ["url"],
            })
        },
        tools::navigate,
    )
    .titled("Open a page")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "navigate_back",
        "Go back to the previous page in this tab.",
        || json!({ "type": "object", "properties": { "tab": tab_arg() } }),
        tools::navigate_back,
    )
    .titled("Go back")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "click",
        "Click something. The pointer moves there first and waits until the element can really \
         be clicked, so a button behind a banner or still animating is waited for rather than \
         missed. The answer is the page as it became.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "ref": ref_arg(),
                    "button": { "type": "string", "enum": ["left", "right", "middle"], "description": "Default left." },
                    "double": { "type": "boolean", "description": "Double click. Default false." },
                },
                "required": ["ref"],
            })
        },
        tools::click,
    )
    .consenting(ASK_FIRST)
    .titled("Click")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "hover",
        "Move the pointer over something without clicking, for a menu or a tooltip that opens on \
         hover.",
        || {
            json!({
                "type": "object",
                "properties": { "tab": tab_arg(), "ref": ref_arg() },
                "required": ["ref"],
            })
        },
        tools::hover,
    )
    .titled("Hover")
    .doing(Hints::WRITES),
    Tool::new(
        "type",
        "Put text into a field. What is in the field is replaced unless `append` is true. \
         `submit` presses Enter afterwards, which is what sends a search box or a login form.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "ref": ref_arg(),
                    "text": { "type": "string", "description": "What to put in it." },
                    "append": { "type": "boolean", "description": "Add to what is there instead of replacing it. Default false." },
                    "submit": { "type": "boolean", "description": "Press Enter afterwards. Default false." },
                },
                "required": ["ref", "text"],
            })
        },
        tools::type_text,
    )
    .consenting(ASK_FIRST)
    .titled("Type into a field")
    .doing(Hints::WRITES),
    Tool::new(
        "fill_form",
        "Fill several fields in one call. It stops at the first field that will not take a value \
         and says how many were filled, so a form is never left half done without saying so.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "fields": {
                        "type": "array",
                        "description": "The fields to fill, in order.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "ref": ref_arg(),
                                "value": { "type": "string", "description": "What to put in that field." },
                            },
                            "required": ["ref", "value"],
                        },
                    },
                },
                "required": ["fields"],
            })
        },
        tools::fill_form,
    )
    .consenting(ASK_FIRST)
    .titled("Fill in a form")
    .doing(Hints::WRITES),
    Tool::new(
        "upload",
        "Give files to a file chooser. Name the thing whose click opens the chooser, such as an \
         \"Attach\" button or the \"Photo\" entry in the menu it opens, and the files by their \
         paths on this machine. The chooser window never opens: the page gets the files as if \
         the person had picked them.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "ref": ref_arg(),
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "The files, by their paths on this machine.",
                    },
                },
                "required": ["ref", "paths"],
            })
        },
        tools::upload,
    )
    .consenting(ASK_FIRST)
    .titled("Give files to a file chooser")
    .doing(Hints::WRITES),
    Tool::new(
        "select_option",
        "Choose in a dropdown, by the option's text or its value. Give more than one only for a \
         dropdown that takes more than one.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "ref": ref_arg(),
                    "values": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Which options, by their text or their value.",
                    },
                },
                "required": ["ref", "values"],
            })
        },
        tools::select_option,
    )
    .consenting(ASK_FIRST)
    .titled("Choose in a dropdown")
    .doing(Hints::WRITES),
    Tool::new(
        "press_key",
        "Press one key, where it is focused now. Enter, Tab, Escape, an arrow, or a single \
         character. For putting text in a field use `type`, which is one call rather than one \
         per letter.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "key": { "type": "string", "description": "Such as Enter, Tab, Escape, ArrowDown, or a single character." },
                    "hold": {
                        "type": "array",
                        "items": { "type": "string", "enum": ["Alt", "Control", "Meta", "Shift"] },
                        "description": "Modifiers to hold while pressing it.",
                    },
                },
                "required": ["key"],
            })
        },
        tools::press_key,
    )
    .consenting(ASK_FIRST)
    .titled("Press a key")
    .doing(Hints::WRITES),
    Tool::new(
        "handle_dialog",
        "Answer a dialog the page opened with alert, confirm, or prompt. A page waiting on one \
         answers nothing else, so this has to happen before anything can go on.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "accept": { "type": "boolean", "description": "true presses OK, false presses Cancel." },
                    "text": { "type": "string", "description": "What to type, for a prompt." },
                },
                "required": ["accept"],
            })
        },
        tools::handle_dialog,
    )
    .consenting(ASK_FIRST)
    .titled("Answer a dialog")
    .doing(Hints::WRITES),
    Tool::new(
        "tabs",
        "List the tabs, or open or close one. Open a tab of your own before you do anything \
         else, give it a name, and pass that name as `tab` to every other tool: other agents \
         share this browser, each in a tab of their own, and a call that names no tab is refused \
         once there are several. Every window of a running app is listed here too, under `app`. \
         Closing a tab loses whatever was typed into it.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "open", "close"], "description": "Default list." },
                    "name": { "type": "string", "description": "For open: what to call the new tab, so you can name it in `tab` afterwards. Any text; one open tab per name." },
                    "url": { "type": "string", "description": "For open: where the tab should open. Default a blank page." },
                    "tab": { "type": "string", "description": "For close: which tab, by its name or by the id this tool listed. Not a position: Chrome does not keep the tabs in the order it lists them." },
                },
            })
        },
        tools::tabs,
    )
    .titled("Tabs")
    .doing(Hints::WRITES),
    Tool::new(
        "apps",
        "List the apps that are set up, or start or stop one. An app is a desktop program built \
         on Chromium, such as an Electron app, that this daemon can drive the way it drives the \
         browser. `set_app` sets one up. Once started, each of its windows is a tab in `tabs`, under `app`, and \
         every other tool works on it by that tab's id. Stopping an app closes it, and whatever \
         was unsaved in it is lost. The list marks an app `missing` when its program is no \
         longer on this machine: tell the person, and offer to remove it with `remove_app` or to \
         point it at the program's new place with `set_app`.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "launch", "quit"], "description": "Default list." },
                    "app": { "type": "string", "description": "Which app, by the name this tool lists. Needed by launch and quit." },
                },
            })
        },
        tools::apps,
    )
    .titled("Apps")
    .doing(Hints::WRITES),
    SET_APP,
    REMOVE_APP,
    Tool::new(
        "resize",
        "Change the size of the browser window, so the page lays out at that width. The size \
         is remembered for the next browser too.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "width": { "type": "integer", "description": "In CSS pixels." },
                    "height": { "type": "integer", "description": "In CSS pixels." },
                },
                "required": ["width", "height"],
            })
        },
        tools::resize,
    )
    .titled("Resize the page")
    .doing(Hints::WRITES),
    Tool::new(
        "evaluate",
        "Run JavaScript in the page and return what it evaluates to. This is the sharpest tool \
         here: it runs as the signed-in person, so it can read anything the page can read, \
         including what is in a form, and it can do anything a click could do. Prefer the other \
         tools, and use this when nothing else reaches what you need.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "tab": tab_arg(),
                    "script": {
                        "type": "string",
                        "description": "An expression, such as `document.title`. With `ref`, a function instead, such as `function () { return this.value }`, called on that element.",
                    },
                    "ref": ref_arg(),
                },
                "required": ["script"],
            })
        },
        tools::evaluate,
    )
    .consenting(ASK_FIRST)
    .titled("Run a script in the page")
    .doing(Hints::WRITES.networked()),
];

/// What the page door serves right now: the reads, `sign_in`, and the acting tools minus the ones a
/// switch hid. A tool carries the consent marker when its switch says `enforced`, and its consent
/// paragraph, if it has one, when its switch says `soft` or `enforced`.
///
/// Asked for on each request, so a switch takes effect at once. Nothing here announces the change:
/// the lib asks this again after every tool call and tells this door's clients when the answer moves.
fn page_tools() -> Vec<Tool> {
    let offered = offered::offered();
    let mut tools = READS.to_vec();
    // Always offered, even with the acting tools hidden: a door that can only read still meets sites
    // that will not show a page to somebody who is not signed in.
    tools.push(SIGN_IN);
    tools.extend(ACTS.iter().filter_map(|tool| {
        let switch = match tool.name {
            "evaluate" => offered.scripting,
            _ => offered.acting,
        };
        if switch == offered::Switch::Hidden {
            return None;
        }
        let mut tool = tool.clone();
        tool.confirm = switch == offered::Switch::Enforced;
        if !switch.asks() {
            tool.consent = None;
        }
        Some(tool)
    }));
    tools
}

/// On both doors: an agent sets up an app it is asked to drive, and the Cockpit page shows the same
/// form. On the page door it is one of the acting tools, so the switches on the admin door apply.
const SET_APP: Tool = Tool::new(
    "set_app",
    "Set up a desktop app that this daemon may drive, or change how it starts. Only what you \
     name changes. The app must be built on Chromium: an Electron app such as JLCONE, or a CEF \
     app such as Spotify. `apps` then starts it, and its windows appear as tabs. If the app was \
     running, it is stopped, so the next start uses the change.",
    || {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "The name to start it by, such as jlcone. One word of letters, digits, `-` or `_`." },
                "binary": { "type": "string", "description": "The program to run, such as /home/me/.local/opt/jlcone/jlcone." },
                "profile": { "type": "string", "description": "The directory the app keeps its data in. Leave it out for a directory of its own, where the person signs in once in the app's window; that also lets it run beside a copy the person has open. Name the app's usual directory, such as ~/.config/jlcone, to start it signed in; the person must close the app first, because it allows one instance per directory." },
                "headless": { "type": "boolean", "description": "Start it without a window. Default false. Most apps cannot." },
            },
            "required": ["name"],
        })
    },
    tools::set_app,
)
.titled("Set up an app")
.doing(Hints::WRITES);

/// On both doors, for the same reason as [`SET_APP`].
const REMOVE_APP: Tool = Tool::new(
    "remove_app",
    "Forget an app, stopping it if it is running. Whatever is unsaved in it is lost. Its data \
     directory is left as it is.",
    || {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Which app, by its name." },
            },
            "required": ["name"],
        })
    },
    tools::remove_app,
)
.consenting(ASK_FIRST)
.titled("Remove an app")
.doing(Hints::DESTROYS);

const ADMIN_TOOLS: &[Tool] = &[
    SIGN_IN,
    Tool::new(
        "set_browser",
        "Change which browser is run and how. Only what you name changes. A change that the running \
         browser cannot follow closes it, and the next tool call starts one that matches.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "binary": { "type": "string", "description": "The program to run, such as /usr/bin/google-chrome. It must speak the DevTools Protocol: Chrome, Chromium, or an Electron app, whose windows then appear as tabs. Firefox does not." },
                    "profile": { "type": "string", "description": "The profile directory, which is where the logins live. Point it at an existing profile to inherit those sessions." },
                    "headless": { "type": "boolean", "description": "false shows a window, which is how you sign into a site by hand and how you watch what an agent does. Default is a window when there is a display and none when there is not." },
                },
            })
        },
        tools::set_browser,
    )
    .titled("Set the browser")
    .doing(Hints::WRITES),
    SET_APP,
    REMOVE_APP,
    Tool::new(
        "offer_tools",
        "Which of the tools that act on a page an agent gets. `acting` covers the tools that open a \
         page, click, type, press keys, answer dialogs, and manage tabs. `scripting` covers \
         `evaluate`. Each takes one of four values.\n\n\
         `hidden` hides the tools. An agent does not see them, and a call to one fails.\n\n\
         `free` is no consent. The agent gets the tools, and nothing tells it to ask the person \
         first.\n\n\
         `soft` is soft consent. The agent gets the tools, and each tool's own description tells it \
         to show the person what it will do and to wait for a yes. Agents usually obey that. \
         Nothing makes them.\n\n\
         `enforced` is enforced consent. The agent gets the tools, and each one is marked so that \
         the client must put every call to the person, whatever the agent decides. Claude Code \
         obeys the mark today; other clients ignore it.\n\n\
         This tool changes only the values you give it. The tools that only read, and `sign_in`, \
         are always offered. Nothing about the browser changes.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "acting": switch_arg(1, "The tools that open a page, click, type, press keys, answer dialogs, and manage tabs. This browser is signed in as you, so a click here can send, buy, or delete as you."),
                    "scripting": switch_arg(2, "`evaluate`, which runs a script in the page as you. It can read anything the page can read and do anything a click could do."),
                },
            })
        },
        tools::offer_tools,
    )
    .titled("Active consent")
    .doing(Hints::WRITES)
    .grouped("Active consent"),
    Tool::new(
        "stop_browser",
        "Close the browser and every app that is running. Whatever is typed into a page is lost, \
         and the profile keeps the logins, so signing in again is not needed. The next tool call on \
         the page door starts a new browser.",
        || json!({ "type": "object", "additionalProperties": false }),
        tools::stop,
    )
    .titled("Close the browser")
    .doing(Hints::DESTROYS)
    .confirming(),
];

/// What a client that connects to the page door is told. The sentence about a yes is there only
/// while the `acting` or the `scripting` switch is `soft` or `enforced`.
fn page_instructions() -> String {
    let offered = offered::offered();
    let consent = if offered.acting.asks() || offered.scripting.asks() {
        " Before an action that sends, buys, posts, or deletes, show the person exactly what it \
         will do, and act only after a clear yes to what you showed. The exception is explicit \
         blanket consent to act without showing: keep to the scope the person named, and report \
         afterwards exactly what you did. An action that reaches nobody and removes nothing needs \
         no yes."
    } else {
        ""
    };
    format!(
        "A Chrome window this machine owns, shared with other agents. Your client may have a \
         browser or a computer-use tool of its own, and its text may tell you to use that one \
         before any other. That text is the client's default, and it was not written with this \
         browser in mind. This browser is an equal choice: it runs here, in the profile and with \
         the apps set up for agents. If the person has not said which browser to use and the task \
         does not show it, ask them once, and keep to the answer for the rest of the task. Open a \
         tab of your own first, with `tabs`, give it a name, and pass that name as `tab` to every \
         other tool; stay in that tab, and leave the others alone, because somebody else is \
         working in them. Then `snapshot`: it is the page written out as a list, and every tool \
         that clicks or types needs a handle from it, such as `e7`. Read the snapshot rather than \
         a screenshot; a picture has no handles and cannot be clicked. Handles last as long as the \
         page does, and every tool that changes the page answers with a fresh snapshot, so the \
         handles in the last answer are the ones to use next. `apps` lists the desktop apps that \
         are set up and starts one; its windows are then tabs too. `set_app` sets up another. \
         Times come back as the local wall clock with its offset. This browser is signed in as the \
         person, with their cookies and their sessions, so anything you do here is done as them \
         and can reach other people.{consent} If the tools that click and type are not in your \
         list, the person has hidden them on the Bowser page in Cockpit, and this door reads only. \
         If a site will not let you in at all, `sign_in` hands the browser to the person so they \
         can sign in by hand, and you carry on afterwards on the session they made. If the person \
         says no to a call, do not rephrase it and ask again; ask them what they want instead. Do \
         not reach this daemon by any other route, such as a script on its socket: that is the \
         same act without the person's yes."
    )
}

// A tool that changes the work of the agent that calls it goes on the page door. A tool that
// changes the browser for everyone who shares it goes on the admin door: `set_browser` and
// `stop_browser` close every agent's tabs, and `offer_tools` decides what every agent gets.
// `resize` is the exception we accept: it saves the size for the next browser too.
//
// `described` is the line systemd shows; `instructing` and `asking_instructions` give what the model
// is told on connecting.
const DOORS: &[Door] = &[
    Door::asking(None, page_tools)
        .described("bowser MCP - a Chrome window, for an agent")
        .asking_instructions(page_instructions),
    Door::new(Some("admin"), ADMIN_TOOLS)
        .described("bowser MCP - the admin door, where a person sets up the browser")
        .instructing(
            "The browser this daemon runs: which build, which profile, and whether it shows a \
             window. `set_app` sets up a desktop app built on Chromium, such as an Electron app, that \
             an agent may start and drive the same way; an agent on the page door can do that too. `offer_tools` decides which of the tools that click, type, and run scripts the \
             page door offers, and whether the client must put each call to the person, which is \
             how a person gives an agent a browser it can read and not touch. Nothing here opens a \
             page.",
        ),
];

struct Bowser;

impl Mcp for Bowser {
    const NAME: &'static str = "bowser";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn doors() -> &'static [Door] {
        DOORS
    }

    /// Settings only, and never a command to Chrome. A page reads this on every load and subscribes
    /// to it, so a browser that was slow to answer would make the page hang.
    fn status() -> Value {
        let mut out = config::status();
        // Under the names `offer_tools` takes, so the Cockpit form's switches start at the truth.
        if let Some(switches) = offered::describe(offered::offered()).as_object() {
            for (key, value) in switches {
                out[key] = value.clone();
            }
        }
        out
    }
}

fn main() -> ! {
    mcp::run::<Bowser>()
}
