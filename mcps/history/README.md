# History

Search conversations from OpenCode, Claude Code, Codex, and Agy in one local index.
Find a conversation, read its turns, and get the command that resumes it in its working directory.

History opens the client stores read-only. It keeps searchable copies in its own cache and never changes the original conversations.

## Install and configure

From the repository root:

```sh
cargo xtask install history
```

The command installs the daemon, enables its sockets, and builds the Cockpit page when Bun is available.
Use the registration command it prints to connect your agent to `mcp-history.sock`.
The Cockpit page uses `mcp-history-admin.sock` for settings and the bare door for refreshes.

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

## Agent tools

| Tool | Use |
|---|---|
| `find_chats` | Find matching conversations, with match counts and an opening excerpt |
| `search` | Find individual matching turns |
| `read_chat` | Read a window of turns from the current source files |
| `list_chats` | List conversations by their most recent turn |
| `continue_command` | Return a shell command to resume a conversation; it does not run the command |
| `refresh` | Update the search index and optionally wait for completion |

Start with `find_chats`, then use its `client` and `session` values with `read_chat`.
For a result from `search`, pass its `turn` value as `around` to read the surrounding turns.

`find_chats` requires every query word somewhere in the same conversation. The words can occur in separate turns.
`search` requires every query word in the same turn. The last word can be a prefix in either tool.
Neither tool infers synonyms or translates words.

Start with one distinctive clue and leave filters unset unless you know they apply.
Search independent clues in parallel, or combine them with `find_chats` when they belong to one conversation.
Use the returned evidence turn numbers to read a small window with `read_chat`.
If nothing matches, remove guessed filters and try another spelling or language.
Searches read what the index has not caught up with, so recent messages are included without a
refresh. The answer says how many turns came from the sources and which conversations had them.

Both search responses include source counts, source availability, refresh status, and refresh errors.
These describe the configured local stores. ChatGPT web conversations are not included.
A missing result does not prove that a conversation never existed.
They accept `client`, `directory`, `since`, `until`, `role`, and `sub` filters.
`directory` matches part of the working-directory path. Dates use local midnight; full times can include an offset.
The default excludes subagent turns. Set `sub: true` to include them.

`search` returns 25 turns by default. `find_chats` returns 15 conversations, and `list_chats` returns 20.
Each accepts `limit`, capped at 200 results. Conversation match counts include all matching turns, before that result limit.

`read_chat` starts at turn 1 unless you give `first` or `around`. It defaults to 30 turns and 4,000 characters per turn.
Use `count` and `chars` to change those limits. Turn numbers start at 1.
Source readers retain at most 64 KiB of text per turn, followed by a truncation marker.
Raising `chars` cannot recover text beyond that source-reader limit.

`continue_command` uses the client's resume option and quotes paths and IDs where the shell requires it.
The command includes `cd -- <directory> &&` when the source records a working directory.

`refresh` accepts `wait` from 0 to 60 seconds, with a default of 60.
If the wait ends first, the refresh continues in the background. Another call waits for the running refresh.

## Cockpit tools

The admin door provides these tools:

- `who`: report paths, detection settings, and index counts.
- `detect`: propose source paths without saving them.
- `set_client`: save a path, an Autodetect setting, or both.
- `forget_index`: delete the cache after confirmation. It refuses while a refresh runs.

The page shows refresh progress and errors. Status updates preserve unsaved edits.
If a connection fails after a daemon restart, reload the page.

## Storage and refreshes

| Data | Default path |
|---|---|
| Source settings | `~/.config/mcp-history/clients.json` |
| Search index | `~/.cache/mcp-history/index.sqlite` |
| Optional service environment | `~/.config/mcp-history/env` |

Settings follow `XDG_CONFIG_HOME`; the index follows `XDG_CACHE_HOME`.
The systemd environment file stays at the default path above.
The index directory has mode `0700`, and the index file has mode `0600`.
Only the owner can read the cached conversations.

A read that searches answers from the index and from the conversations whose source changed since the
index read them: the part of a source that is newer than the index is read from the source itself and
searched with the rest. That read writes nothing, waits for nothing, and is bounded: the newest
conversations, and a size limit, with what it left named in the answer.

A refresh starts when the daemon starts. Further refreshes happen when you call `refresh`, select
**Read what is new**, or after a search that found a source newer than the index, at most once an hour.
The hourly read is what keeps the index from falling behind, so a search usually has little to read.
A large initial index can take several minutes; searches answer from the sources and the finished
entries while it runs.

Searches use separate read-only SQLite connections with WAL enabled.
They read committed data while a refresh writes. Cache removal waits for active connections to close.
Each changed conversation updates its entries in one transaction.
Change markers include source paths, transcript files, and timestamps. Agy markers also track its SQLite write-ahead log.
A conversation split across continuation files has one index entry with the turns from those files.
`read_chat` reads current files, so it can include turns that a search has not indexed yet, as a
search does for the conversations whose source changed.

An unreadable store keeps its previous search results and reports an error.
A successful scan removes conversations that no longer exist. An empty source path removes that client's results on refresh.
Malformed settings report an error instead of clearing the index.

Use **Throw the index away** if the cache needs rebuilding. Searches still answer from the sources
while the index is empty, and the next read builds it again.
Deleting the index does not delete source conversations.

## Reader limits

Claude Code and Codex readers remove recognized harness instructions from user turns.
The readers omit model reasoning and image payloads. They retain tool calls and text output.
Format changes in a client can require changes to its reader.

The OpenCode reader requires `session_v2` and `session_message`. It reports an error for older database schemas.
The Agy reader uses observed protobuf fields, documented in [src/source/agy.rs](src/source/agy.rs).
Unknown fields are skipped.

## Tests

Tests create synthetic client stores and start an isolated daemon. They do not read your saved conversations.

```sh
cargo test -p history
cargo test -p history --features modern
cd ui
bun run check
bun test history/panel.test.ts
```
