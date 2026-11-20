# History

Search conversations from OpenCode, Claude Code, Codex, and Agy in one local index.
Find a conversation, read its turns, and get the command that resumes it in its working directory.

History opens the client stores read-only and never changes the original conversations.
Its index keeps every conversation that it has read, also after the conversation left its store, so
you can find things as far back as History has read them.
The one exception is the archive, which is off until you turn it on. It moves old conversations to
another place, such as a folder on Google Drive, and keeps them searchable here. See [Archive](#archive).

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
| `read_chat` | Read a window of turns from the current source files, or from the index for an archived conversation |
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
- `set_archive`: save the archive settings, and turn the archive on or off.
- `plan_archive`: list what the archive would move now. It writes nothing.
- `restore_chat`: copy one archived conversation back into its client's store.

The page shows refresh progress and errors. Status updates preserve unsaved edits.
If a connection fails after a daemon restart, reload the page.

## Storage and refreshes

| Data | Default path |
|---|---|
| Source settings | `~/.config/mcp-history/clients.json` |
| Archive settings | `~/.config/mcp-history/archive.json` |
| Search index | `~/.local/share/mcp-history/index.sqlite` |
| Optional service environment | `~/.config/mcp-history/env` |

Settings follow `XDG_CONFIG_HOME`; the index follows `XDG_DATA_HOME`.
The systemd environment file stays at the default path above.
The index directory has mode `0700`, and the index file has mode `0600`.
Only the owner can read the indexed conversations.

The index is in the data directory because it can hold the only local copy of a conversation.
An index from an older version, in `~/.cache/mcp-history/`, moves to the new place on the first
start. A newer schema adds columns and keeps every row; History never drops an index file.

A read that searches answers from the index and from the conversations whose source changed since the
index read them: the part of a source that is newer than the index is read from the source itself and
searched with the rest. A conversation that its client rewrote is read whole. That read writes
nothing and waits for nothing. It is bounded, for an index that is far behind, such as at the first
start: at most 12 conversations, the newest first, 2,000 turns, and 32 MiB for a conversation read
whole. The answer names what it left. With the five-minute refresh, a search usually reads a few
conversations; on 2026-11-12 a search took 0.3 to 0.5 s on this machine.

A refresh starts when the daemon starts, and then every five minutes. You can also call `refresh` or
select **Read what is new**. A refresh with nothing changed only lists the stores and compares change
markers, which took 0.17 s for 1,678 conversations. So the index stays close to the sources, and a
search has little to read itself. A refresh writes to the journal only when it read, marked or moved
a conversation. A large initial index can take several minutes; searches answer from the sources and
the finished entries while it runs.

While the archive has a destination, the first refresh lists the destination and reads back what
the index lacks. It does that again only when the destination changes, because the listing is a
network call.

Searches use separate read-only SQLite connections with WAL enabled.
They read committed data while a refresh writes. One answer reads one snapshot of the index: the
change markers, the turns read from the sources after them, and every query see the same moment,
also when a refresh commits during the answer.
Each changed conversation updates its entries in one transaction.
Change markers include source paths, transcript files, and timestamps. Agy markers also track its SQLite write-ahead log.
A conversation split across continuation files has one index entry with the turns from those files.
`read_chat` reads current files, so it can include turns that a search has not indexed yet, as a
search does for the conversations whose source changed.

The index keeps a conversation that left its store. A client deleted or moved it, the archive moved
it, a person deleted it, or a reader no longer sees its file; History cannot tell these apart. The
conversation stays searchable and readable from the index, and the answers say `"files": "gone"`,
or `"files": "archive"` when the archive holds it. `continue_command` cannot resume it. When the
file comes back, the conversation is local again.

When a client rewrites a conversation and the new version no longer holds some turns, the index
keeps those turns as a conversation of their own, `<id>@<seconds>`, titled "(earlier turns)" and
marked gone. A turn that only grew, as a streamed answer does, counts as kept.

An unreadable store and an empty source path leave that client's conversations as they are, and an
unreadable store reports an error. Malformed settings report an error and change nothing.

## Archive

The archive keeps the local stores small. While it is on, each refresh moves the conversations that
are due to an rclone destination, removes the local copies, and keeps them searchable. It is off by
default, because turning it on is your standing yes to removing conversations from the agents' own
stores. Look at **What would move** before you turn it on.

A conversation is due when its last change is older than `older_than_days`, 30 by default. When a
client still holds more than `most_per_client` bytes, 2.5 GB by default, its oldest conversations are
due too, until it holds less. A conversation that changed in the last 7 days is never due, and
neither is one restored in the last 7 days. An Agy conversation whose database a process holds open
waits for the next refresh.

The destination is any rclone remote and path, such as `gdrive:Backups/agent-transcripts`, or a
local path. History runs `rclone` with your own rclone configuration. It does not write through an
rclone mount: a mount with a write cache uploads later, so a delete after the write could run before
the upload ends.

The archive keeps each client's own files, in the client's own layout, under one folder per client:

```text
<destination>/claude/<project>/<id>.jsonl        and the <id>/ folder beside it
<destination>/codex/<year>/<month>/<day>/rollout-*.jsonl
<destination>/agy/conversations/<id>.db          and brain/<id>/
<destination>/opencode/<id>.db                   one root conversation and its children
```

OpenCode keeps every conversation in one database, so History writes one small SQLite file per root
conversation, with the rows of that conversation and its children. The OpenCode reader reads that
file as it reads the full database.

One move has four steps. A crash between two steps loses nothing.

1. Copy the files with `rclone copy`, and compare the hashes on both sides with `rclone check`.
2. Mark the conversation as archived in the index.
3. Read the change marker again. If the conversation changed during the copy, take the mark off and
   stop.
4. Remove the local copy. History deletes the files for Claude Code, Codex, and Agy. For OpenCode it
   runs `opencode session delete <id>`, which also deletes the children, so History never writes
   OpenCode's database.

An archived conversation stays in the index. `search`, `find_chats`, `list_chats`, and `read_chat`
answer from the index without the network. `read_chat` says that the conversation is archived, and
`continue_command` says that it must be restored first. The index holds at most 64 KiB of text per
turn, so that is also the limit for an archived conversation.

The first refresh with a destination set lists the destination, also while the archive is off. It
does that again when the destination changes, or when the last listing failed. Files that no
archived conversation in the index names are downloaded into the cache directory, read, and deleted
again. That is how a lost index, or one on another machine, gets the archived conversations
back. When the destination
cannot be reached, the index keeps what it has and the refresh reports the error.

**Bring a conversation back** copies the files back into the client's store and checks them. The
archive keeps its copy. OpenCode has no import command, so an archived OpenCode conversation can be
searched and read, but not restored.

OpenCode's database file does not shrink when rows are deleted. SQLite reuses the free pages, so the
file stops growing. History counts an OpenCode conversation by the bytes of its rows, and it never
vacuums OpenCode's database.

### Measured on Google Drive

Measured on 2026-11-20 with the destination `gdrive:Backups/agent-transcripts`, on one laptop.

| Move | Time | For each conversation |
|---|---|---|
| 33 Codex conversations, 26 MB | 8 min 40 s | 16 s |
| 13 OpenCode conversations, 3 MB | 2 min 17 s | 10 s |
| 30 Claude Code conversations and 1 Agy conversation, 132 MB | 11 min 40 s | 22 s |

The time depends on the number of conversations, not on their size, because each move starts `rclone` twice.
Bringing one Codex file back took 9 seconds, and one Agy conversation with 55 files took 39 seconds.
A call can take 30 minutes before History stops it (`RCLONE_LIMIT` in `archive.rs`). That limit only ends a
call that hangs, so the measured times do not change it.

`codex exec resume <id>` resumed a restored conversation with Codex 0.167.0. The restored file was a
compressed `rollout-*.jsonl.zst`. Agy 1.5.7 found and resumed a restored conversation with
`agy --conversation <id>`.

[ISSUES.md](ISSUES.md) lists what is not verified yet.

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
