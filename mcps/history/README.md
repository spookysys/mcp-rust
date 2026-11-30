# History

History lets your agents search and read the saved conversations of each other.
Claude Code, Codex, Agy, and OpenCode each keep a history in a format of their own, and none of them can search the others.
With History, an agent in one system finds what an agent in a different system did, so the work can be coordinated across systems.

Search conversations from OpenCode, Claude Code, Codex, and Agy in one local index.
Find a conversation, read its turns, and get the command that resumes it in its working directory.

History opens the client stores read-only and never changes the original conversations.
Its index keeps every conversation that it has read, also after the conversation left its store, so
you can find things as far back as History has read them.
The one exception is the archive, which is off until you turn it on. It moves old conversations to
another place, such as a folder on Google Drive, and keeps them searchable here. See [Archive](#archive).

## What it looks like

You remember that some agent fixed a time zone fault last month, but not which one. This is an
example of an exchange, not a recording:

1. You ask your agent in Claude Code: "Which session fixed the time zone fault in the calendar?"
2. The agent calls `find_chats` with the query `timezone caldav`. The answer lists a Codex
   conversation, with its working directory and the numbers of the turns that match.
3. The agent calls `read_chat` for that conversation, around one of those turns, and tells you what
   the Codex session changed.
4. The agent calls `continue_command`. It gets a shell command that resumes the Codex conversation
   in its directory, and you run it if you want to continue there.

## Setup

From the repository root:

```sh
cargo xtask install history
```

The command installs the daemon, enables its sockets, and builds the Cockpit page when Bun is available.
First do the common steps in the [main README](../../README.md#setting-up).
The **Chat history** entry in Cockpit opens the page of this server. The [main README](../../README.md#configuration-through-cockpit) tells you which packages Cockpit needs, how the pages are installed, and how to open them.
Use the registration command it prints to connect your agent to `mcp-history.sock`.
The Cockpit page uses `mcp-history-admin.sock` for settings and the bare door for refreshes.

History needs no account and no API key. Search and reading need no more packages.
The [archive](#archive) is optional and needs `rclone`, with a remote that you configured in rclone.
It also runs the `opencode` command to remove an archived OpenCode conversation.
On Fedora:

```sh
sudo dnf install rclone
```

On its first start, History looks in the default locations below and saves the paths it finds.
Later starts use the saved settings. They do not run detection again.

| Client | Default source | Format |
|---|---|---|
| OpenCode | `~/.local/share/opencode/opencode.db` | SQLite tables `session_v2` and `session_message` |
| Claude Code | `~/.claude/projects/` | JSONL transcripts under project directories |
| Codex | `~/.codex/sessions/` | JSONL transcripts under year, month, and day directories; older ones compressed as `.jsonl.zst` |
| Agy (Antigravity) | `~/.gemini/antigravity-cli/conversations/` | SQLite files with protobuf turns; metadata in the adjacent `conversation_summaries.db` |

Detection also checks `XDG_DATA_HOME` for OpenCode, `CLAUDE_CONFIG_DIR` for Claude Code,
`CODEX_HOME` for Codex, and `ANTIGRAVITY_HOME` for Agy. These variables must reach the daemon's environment.
When several candidates contain conversations, detection selects the candidate with the most conversations.

Open **Chat history** in Cockpit to change a path. **Autodetect checked** fills the checked rows without saving them.
**Save changes** saves the rows you changed. Then select **Read what is new** to update the index.
Use a full path; the daemon does not expand `~`. An empty path disables that source on the next refresh.
The Autodetect checkbox controls the button, not whether History reads that client.

## Tools

| Tool | Use |
|---|---|
| `find_chats` | Find matching conversations, with match counts and an opening excerpt |
| `search` | Find individual matching turns |
| `read_chat` | Read a window of turns from the current source files, or from the index for an archived conversation |
| `list_chats` | List conversations by their most recent turn |
| `continue_command` | Return a shell command to resume a conversation; it does not run the command |
| `refresh` | Update the search index and optionally wait for completion |

Start with `find_chats`, then use its `client` and `session` values with `read_chat`.
For a result from `search`, pass its `turn` value as `around` to read the surrounding turns.

[DESIGN.md](DESIGN.md) has the search rules, the result limits, and the tools of the admin door.

## Storage

| Data | Default path |
|---|---|
| Source settings | `~/.config/mcp-history/clients.json` |
| Archive settings | `~/.config/mcp-history/archive.json` |
| Search index | `~/.local/share/mcp-history/index.sqlite` |

Only you can read the index. It can hold the only local copy of a conversation, so do not delete
it as if it were a cache.

## Archive

The archive is optional and off by default. While it is on, each refresh moves old conversations to
an rclone destination, such as a folder on Google Drive, removes the local copies, and keeps them
searchable here. To turn it on is your standing yes to the removal of conversations from the stores
of the agents. Look at **What would move** on the page before you turn it on.
[DESIGN.md](DESIGN.md#archive) has the rules and the measured times.

## Limits

- History reads the stores of the four clients in the table above. ChatGPT web conversations are not included.
- The search is a keyword search. It does not infer synonyms or translate words.
- The index holds a maximum of 64 KiB of text for each turn.
- An archived OpenCode conversation can be searched and read, but not restored.
- [ISSUES.md](ISSUES.md) lists what is not verified.


## More

- [DESIGN.md](DESIGN.md): search rules, the admin tools, refreshes, the archive, reader limits, and
  tests.
- [ISSUES.md](ISSUES.md): what is not verified.
