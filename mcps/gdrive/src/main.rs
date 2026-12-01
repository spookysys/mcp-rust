//! Files on Google Drive, and the cells in a Google spreadsheet.
//!
//! Nothing is mirrored here. Every read is a request to Google, so what a tool reports is what is there
//! at that moment. The cost is that none of the drive tools answers while Google is unreachable, and
//! that is the trade this backend makes: a shared document that somebody else edits is worse to hold a
//! stale copy of than to fetch each time.
//!
//! Two doors. The bare `mcp-gdrive.sock` serves the drive: searching, reading, downloading, and the
//! cells of a spreadsheet. `mcp-gdrive-admin.sock` serves the account: the OAuth client, the refresh
//! token, and a connection test. That is the door the Cockpit page opens.
//!
//! `authorise` is on both doors. A token that has lapsed stops every tool on the bare door, and the
//! agent holding the failed call is the one who can open the address for the person. Starting the flow
//! grants the agent nothing: the person chooses the account and says yes in the browser, and no tool
//! returns a secret. The rest of the account stays behind the admin door, so an agent cannot read the
//! client secret, replace it, or forget the account.
//!
//! ```text
//! agent  --> ncat -U          --> mcp-gdrive.sock       --> Drive and Sheets
//! person --> the Cockpit page --> mcp-gdrive-admin.sock --> the account
//! ```
//!
//! This replaces a Node server that reached the same two APIs through `googleapis`. Three things
//! changed with the rewrite, and each is a fault the old one had: a search matches the text inside a
//! document and not only its title; a file too big for a reply goes to disk instead of filling the
//! conversation; and both secrets are in the keyring rather than in a file under `~/.config`.

mod api;
mod authorise;
mod config;
mod oauth;
mod offered;
mod tools;

use mcp::{Door, Hints, Mcp, Tool, Value, json};

/// The rule a tool that changes something carries, as the last paragraph of its description.
///
/// It goes with the tool because a client puts the description in front of the model on every
/// `tools/list`. The model meets the rule at each listing, so a long conversation cannot drift away
/// from it. The drive door says it again in its instructions. On the drive door, both appear only
/// while the tool's switch is `soft` or `enforced`.
///
/// One yes. Nothing here reaches another person: this backend has no way to share a file, invite
/// anybody, or send anything.
const ASK_FIRST: &str = "Do not call this until the person has said yes to this exact action. Tell \
    them what it changes and where, then wait for a clear yes. \"ok\" or no objection is not a yes.";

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

/// The switch a drive tool is behind, or `None` for a tool that only reads.
fn switch_of(tool: &str, offered: offered::Offered) -> Option<offered::Switch> {
    match tool {
        "update_cell" => Some(offered.writing),
        "rename_file" | "move_file" | "create_folder" => Some(offered.organising),
        "trash_file" | "restore_file" => Some(offered.trashing),
        "download_file" => Some(offered.downloading),
        "upload_file" => Some(offered.uploading),
        _ => None,
    }
}

/// What a client that connects to the drive door is told. The sentence about a yes names the tools
/// whose switch is `soft` or `enforced`, and it is absent when there is none.
fn drive_instructions() -> String {
    let offered = offered::offered();
    let asking: Vec<String> = DRIVE_TOOLS
        .iter()
        .filter(|tool| switch_of(tool.name, offered).is_some_and(offered::Switch::asks))
        .map(|tool| format!("`{}`", tool.name))
        .collect();
    let consent = if asking.is_empty() {
        String::new()
    } else {
        format!(
            "These tools need the person to say yes to that exact action first: {}. One yes is \
             enough, because nothing here can share a file, invite anybody, or send anything; an \
             upload lands only in the person's own Drive. ",
            asking.join(", ")
        )
    };
    format!(
        "Files on Google Drive and the cells in a Google spreadsheet, read live rather than from \
         a local copy. Call `search_files` first: every other tool needs a `file_id` from it, and \
         it also reports this machine's clock and zone. A search matches the text inside a file as \
         well as its name, so search for what the document says, not only for what it is called. \
         Times come back as the local wall clock with its offset, such as \
         2026-08-21T16:30:00+02:00. `read_file` returns text and says so when a file has none; \
         `download_file` puts anything on disk and returns the path, which is also the way to \
         handle a file too big to read into the conversation. {consent}When a call says the token \
         has expired, call `authorise` and open the address it answers with; the person says yes \
         to Google there."
    )
}

/// What the drive door serves right now.
///
/// Asked for on each request, so a switch takes effect at once. Nothing here announces the change:
/// the lib asks this again after every tool call and tells the drive door's clients when the answer
/// moves.
fn drive_tools() -> Vec<Tool> {
    let offered = offered::offered();
    let mut tools: Vec<Tool> = DRIVE_TOOLS
        .iter()
        .filter_map(|tool| {
            let Some(switch) = switch_of(tool.name, offered) else {
                return Some(tool.clone());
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
        })
        .collect();
    // Always offered, whatever the switches say: a lapsed token stops every tool above, and hiding the
    // way out would leave the agent holding a failure it cannot answer.
    tools.push(AUTHORISE);
    tools
}

/// The `file_id` argument every tool that addresses one file takes.
fn file_id_arg() -> Value {
    json!({
        "type": "string",
        "description": "The file's `file_id`, exactly as `search_files` returned it.",
    })
}

/// The `spreadsheet_id` argument the two spreadsheet tools take.
fn spreadsheet_arg() -> Value {
    json!({
        "type": "string",
        "description": "The spreadsheet's `file_id`, from `search_files`. It is also the long code in \
                        the middle of the spreadsheet's own web address.",
    })
}

/// On both doors: a lapsed token stops every tool on the bare door, and the agent holding the failed
/// call is the one who can open the address for the person.
///
/// Starting the flow grants an agent nothing. The person chooses the account and says yes in the
/// browser, and no tool returns a secret. The rest of the account - `set_client` and `forget` - stays
/// on the admin door, so the bare door cannot replace the OAuth client or drop the account.
const AUTHORISE: Tool = Tool::new(
    "authorise",
    "Start authorising this daemon with Google. It answers with an address to open; go there, \
     choose your account, and say yes. The daemon listens on a loopback port for Google's answer \
     and stores the token itself, so nothing has to be copied anywhere.\n\n\
     Call this when another tool says the token has expired, and open the address it answers \
     with. The person must say yes there, so tell them before you open it.\n\n\
     This has to be done again about every week. Google expires the token after seven days for a \
     Drive scope unless the app has passed verification, and it will not renew one without being \
     asked: a silent renewal was tried and Google refused it. So this is short rather than rare.",
    || json!({ "type": "object", "additionalProperties": false }),
    tools::authorise,
)
.titled("Authorise")
.doing(Hints::WRITES.networked());

// Sorted by what each does to the world: the three reads, then the two writes. A door with no tool
// that can destroy anything makes that structural rather than something to remember.
const DRIVE_TOOLS: &[Tool] = &[
    Tool::new(
        "search_files",
        "Find files on Drive. The search term is matched against both the file name and the text \
         inside the file, so a document whose title says nothing is still found by what it says. \
         Start here: every other tool needs a `file_id` from this one, and this one also reports the \
         clock and the time zone of the machine.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "What to look for. Empty lists everything, newest change first.",
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["any", "document", "spreadsheet", "presentation", "folder", "pdf", "image", "video"],
                        "description": "Narrow the search to one kind of file. Default any.",
                    },
                    "limit": { "type": "integer", "description": "How many to return. Default 20, most 100." },
                    "page": { "type": "string", "description": "The `next_page` value from a previous call, to read the next batch." },
                },
                "required": ["query"],
            })
        },
        tools::search_files,
    )
    .titled("Find files")
    .doing(Hints::READS.networked()),
    Tool::new(
        "read_file",
        "The text of a file. A Google Doc comes back as Markdown, a Sheet as CSV, and a slide deck as \
         plain text; an uploaded text file comes back as it is. A file with no text form, such as a \
         photograph, is refused and named, and `download_file` is what to call for it instead.",
        || {
            json!({
                "type": "object",
                "properties": { "file_id": file_id_arg() },
                "required": ["file_id"],
            })
        },
        tools::read_file,
    )
    .titled("Read a file")
    .doing(Hints::READS.networked()),
    Tool::new(
        "read_sheet",
        "The cells of one sheet in a spreadsheet, as rows. Without a range it reads the first sheet. \
         Every answer also lists the sheet names in that spreadsheet, so a second call needs no guess \
         about what the tabs are called. Row 1 of `rows` is the first row of the `range` reported back.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "spreadsheet_id": spreadsheet_arg(),
                    "range": {
                        "type": "string",
                        "description": "A sheet name for the whole sheet, such as `Budget`, or an A1 range within one, such as `Budget!A1:D20`. Default the first sheet.",
                    },
                },
                "required": ["spreadsheet_id"],
            })
        },
        tools::read_sheet,
    )
    .titled("Read a spreadsheet")
    .doing(Hints::READS.networked()),
    Tool::new(
        "download_file",
        "Put a file on this machine's disk and return the path to it. This is how to get at \
         anything `read_file` cannot return: a PDF, a picture, an archive. A file made in \
         Google's editors is converted on the way out, a Doc to PDF and a Sheet to .xlsx. An \
         existing file is never overwritten; a second copy gets a number. Say which file you are \
         about to copy and where it will land.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "file_id": file_id_arg(),
                    "directory": {
                        "type": "string",
                        "description": "Where to put it. Default ~/Downloads/drive.",
                    },
                },
                "required": ["file_id"],
            })
        },
        tools::download_file,
    )
    .consenting(ASK_FIRST)
    .titled("Download a file")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "upload_file",
        "Put a file from this machine into Drive. The file leaves this machine, and anyone the \
         folder is shared with can see it. Say which file and which folder before you call this. \
         A file bigger than 5 MB is refused, because Google needs a resumable session for one and \
         this daemon does not open one.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "The file on this machine, by its absolute path.",
                    },
                    "name": {
                        "type": "string",
                        "description": "What to call it on Drive. Default the file's own name.",
                    },
                    "folder_id": {
                        "type": "string",
                        "description": "The `file_id` of the folder to put it in, from `search_files` with kind folder. Without it, the top of the drive.",
                    },
                },
                "required": ["path"],
            })
        },
        tools::upload_file,
    )
    .consenting(ASK_FIRST)
    .titled("Upload a file")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "update_cell",
        "Write one cell of a spreadsheet. The value replaces whatever is in that cell, and the \
         old one is not kept anywhere this daemon can reach. By default Google reads the value \
         the way it reads something a person types into the cell, so a number becomes a number \
         and text beginning with = becomes a formula; `raw` stores it as text exactly as given.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "spreadsheet_id": spreadsheet_arg(),
                    "cell": {
                        "type": "string",
                        "description": "Which cell, in A1 notation with its sheet, such as `Budget!C7`.",
                    },
                    "value": { "type": "string", "description": "What to put in it." },
                    "raw": {
                        "type": "boolean",
                        "description": "true stores the text exactly as given, so `=SUM(A1:A9)` stays that text rather than becoming a formula. Default false.",
                    },
                },
                "required": ["spreadsheet_id", "cell", "value"],
            })
        },
        tools::update_cell,
    )
    .consenting(ASK_FIRST)
    .titled("Write a cell")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "create_folder",
        "Make a folder, at the top of the drive or inside another one.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "What to call it." },
                    "parent_id": { "type": "string", "description": "The `file_id` of the folder to make it in. Without it, the top of the drive." },
                },
                "required": ["name"],
            })
        },
        tools::create_folder,
    )
    .consenting(ASK_FIRST)
    .titled("Make a folder")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "rename_file",
        "Give a file another name. The file itself is untouched, but anybody looking for it \
         under the old name will not find it.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "file_id": file_id_arg(),
                    "name": { "type": "string", "description": "The new name." },
                },
                "required": ["file_id", "name"],
            })
        },
        tools::rename_file,
    )
    .consenting(ASK_FIRST)
    .titled("Rename a file")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "move_file",
        "Move a file into another folder. It leaves every folder it was in. The file is \
         unchanged, and the person who goes looking where they left it is the one who notices.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "file_id": file_id_arg(),
                    "folder_id": { "type": "string", "description": "The `file_id` of the folder to move it into, from `search_files` with kind folder." },
                },
                "required": ["file_id", "folder_id"],
            })
        },
        tools::move_file,
    )
    .consenting(ASK_FIRST)
    .titled("Move a file")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "restore_file",
        "Take a file back out of the bin, to where it was.",
        || {
            json!({
                "type": "object",
                "properties": { "file_id": file_id_arg() },
                "required": ["file_id"],
            })
        },
        tools::restore_file,
    )
    .consenting(ASK_FIRST)
    .titled("Restore from the bin")
    .doing(Hints::WRITES.networked()),
    Tool::new(
        "trash_file",
        "Put a file in Drive's bin. It stays there for thirty days and `restore_file` brings it \
         back; after that Google removes it and nothing here can. This is the nearest thing to \
         deleting that this daemon has, and that is deliberate: there is no tool that deletes \
         for good.",
        || {
            json!({
                "type": "object",
                "properties": { "file_id": file_id_arg() },
                "required": ["file_id"],
            })
        },
        tools::trash_file,
    )
    .consenting(ASK_FIRST)
    .titled("Put a file in the bin")
    .doing(Hints::DESTROYS.networked()),
];

const ADMIN_TOOLS: &[Tool] = &[
    Tool::new(
        "test_connection",
        "Ask Google who this daemon is signed in as. This is the one call that proves the OAuth \
         client, the account, and the refresh token all work together.",
        || json!({ "type": "object", "additionalProperties": false }),
        tools::test_connection,
    )
    .titled("Test the connection")
    .doing(Hints::READS.networked())
    .grouped("Other tools"),
    Tool::new(
        "offer_tools",
        "Which of the Drive tools that change something an agent gets. `writing` covers \
         `update_cell`; `organising` covers renaming, moving and making folders; `trashing` covers \
         the bin; `downloading` covers `download_file`. Each takes one of four values.\n\n\
         `hidden` hides the tool. An agent does not see it, and a call to it fails.\n\n\
         `free` is no consent. The agent gets the tool, and nothing tells it to ask the person \
         first.\n\n\
         `soft` is soft consent. The agent gets the tool, and the tool's own description tells it to \
         show the person what it will do and to wait for a yes. Agents usually obey that. Nothing \
         makes them.\n\n\
         `enforced` is enforced consent. The agent gets the tool, and it is marked so that the \
         client must put every call to the person, whatever the agent decides. Claude Code obeys \
         the mark today; other clients ignore it.\n\n\
         This tool changes only the values you give it. The tools that only read are always offered.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "writing": switch_arg(1, "`update_cell`, which replaces what is in a spreadsheet cell. The old value is not kept anywhere this daemon can reach."),
                    "organising": switch_arg(2, "`rename_file`, `move_file` and `create_folder`. The files are unchanged; somebody looking where they left one is who notices. Not offered by default."),
                    "trashing": switch_arg(3, "`trash_file` and `restore_file`. Drive's bin keeps a file for thirty days, then removes it for good. Not offered by default."),
                    "downloading": switch_arg(4, "`download_file`, which puts a copy of something from Drive on this machine's disk. It never writes over an existing file."),
                    "uploading": switch_arg(5, "`upload_file`, which puts a copy of a file from this machine into Drive, where anyone the drive is shared with may see it."),
                },
            })
        },
        tools::offer_tools,
    )
    .titled("Active consent")
    .doing(Hints::WRITES)
    .grouped("Active consent"),
    AUTHORISE,
    Tool::new(
        "set_client",
        "Set the OAuth client this daemon identifies itself to Google as. Both values come from one \
         client of type Desktop app in the Google Cloud console, and the Drive page in Cockpit links \
         straight to the page that makes one. Desktop is what lets the Authorise button work without \
         you configuring a redirect address. The secret goes in the login keyring and nothing reads \
         it back out; the id is public in OAuth and the card shows it so you can check what you \
         pasted.",
        || {
            json!({
                "type": "object",
                "properties": {
                    "client_id": {
                        "type": "string",
                        "description": "The client id, which ends in .apps.googleusercontent.com.",
                    },
                    "client_secret": {
                        "type": "string",
                        "format": "password",
                        "description": "The client secret from the same OAuth client.",
                    },
                },
                "required": ["client_id", "client_secret"],
            })
        },
        tools::set_client,
    )
    .titled("Set the OAuth client")
    .doing(Hints::WRITES),
    Tool::new(
        "forget",
        "Remove the account and the OAuth client from this machine, and delete both secrets from \
         the keyring. Nothing on Drive changes; this daemon simply stops being able to reach it. \
         Neither secret can be recovered from here afterwards.",
        || json!({ "type": "object", "additionalProperties": false }),
        tools::forget,
    )
    .consenting(ASK_FIRST)
    .titled("Forget the account")
    .doing(Hints::DESTROYS)
    .confirming()
    .grouped("Other tools"),
];

// `described` is the line systemd shows; `instructing` and `asking_instructions` give what the model
// is told on connecting. They
// are different audiences, and each door says its own, because a client that arrived at the admin door
// should not be told to begin by searching files it cannot reach from there.
const DOORS: &[Door] = &[
    Door::asking(None, drive_tools)
        .described("gdrive MCP - files on Google Drive, for an agent")
        .asking_instructions(drive_instructions),
    Door::new(Some("admin"), ADMIN_TOOLS)
        .described("gdrive MCP - the admin door, where a person sets the Google account")
        .instructing(
            "The Google account this daemon acts as. Two steps: `set_client` once, with the id and \
             secret of a Desktop app OAuth client from the Google Cloud console, and then \
             `authorise`, which answers with an address for the person to open and say yes at. The \
             daemon catches Google's answer itself, so no token is ever copied by hand. `authorise` \
             has to be done again about weekly, because Google expires these tokens after seven days \
             and refuses to renew one silently. `test_connection` is the call that proves it all \
             works. No tool here returns a secret, and nothing anywhere reads one back out.",
        ),
];

struct GDrive;

impl Mcp for GDrive {
    const NAME: &'static str = "gdrive";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn doors() -> &'static [Door] {
        DOORS
    }

    /// Settings and the keyring only, and never a request to Google. A page reads this on every load
    /// and subscribes to it, so a status that signed in would make a slow network into a page that
    /// hangs.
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
    mcp::run::<GDrive>()
}
