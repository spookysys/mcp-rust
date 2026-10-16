# History

Every conversation this machine's coding agents have had with you, in one place, searchable.

Four agents keep a history here and none of them can search the others:

| client | where it keeps it | shape |
|---|---|---|
| OpenCode | `~/.local/share/opencode/opencode.db` | SQLite: a `session_v2` row, then one `session_message` row per turn |
| Claude Code | `~/.claude/projects/<directory>/<session-id>.jsonl` | one JSON object per line, one file per conversation |
| Codex | `~/.codex/sessions/<year>/<month>/<day>/rollout-*.jsonl` | the same, with a `session_meta` line first |
| Agy (Antigravity) | `~/.gemini/antigravity-cli/conversations/<id>.db` | SQLite, with each turn a protobuf message |

This daemon reads all four, puts what was said into one index, and answers three questions: where was
this talked about, what was said there, and how do I carry on with that conversation.

```text
agent  --> ncat -U  --> mcp-history.sock        --> searching and reading
person --> the page --> mcp-history-admin.sock  --> where each history is
```

## What it does not do

It does not write to any of those four stores, and it opens every one of them read-only. Those are
other programs' files, and one of them is probably running while you read this.

The index in `~/.cache/mcp-history` stores searchable copies of the turns. The original files stay in each client's store.
Delete the index and call `refresh` to rebuild it. Only its owner can read the index and enter its directory.

## The tools

On the reading door, which is what an agent uses:

- **`find_chats`** - the words you remember, answered as the conversations that talked about them,
  with how many times each came up. This is the first call: it turns "somewhere we discussed this"
  into a list of conversations to choose from.
- **`search`** - the same search without the roll-up, when what you want is the turns themselves.
- **`read_chat`** - one conversation, a window at a time, read from the client's own store rather
  than from the index, so what comes back is what is on disk now. Every conversation a search finds
  can be read with it.
- **`list_chats`** - the conversations that changed most recently, for when you remember when rather
  than what.
- **`continue_command`** - the two lines that carry one on: `cd <where it ran> && <the agent>
  --resume <id>`, spelled for whichever client it was. Paths and session IDs are quoted for the shell.
- **`refresh`** - read what has changed since the last time. The optional `wait` accepts 0 to 60 seconds.
  The read continues after that wait ends.

On the admin door, which is what the page uses: `who`, `detect`, `set_client`, `forget_index`.

## Where each history is

The daemon looks for the four stores in the places each client uses, once, when it is first started,
and writes down what it found in `~/.config/mcp-history/clients.json`. From then on that file is the
answer: a daemon that quietly changed its mind about where your history is would be a bad thing to
find on a machine where a client has just been moved.

The page is where you change it. Each client has a path and a checkbox; **Autodetect checked** looks
for the clients you ticked and fills in their boxes without saving anything, and **Save changes** is
what keeps. A path that is not a client's store is saved anyway and answered about, because a store
on another disk is a reasonable thing to have, and a wrong path is usually a typo the answer names.

## The index

One SQLite file with an FTS5 table in it, in `~/.cache/mcp-history`. It is a cache in the strict
sense: every row can be built again from the stores it describes, so it is safe to delete at any
moment when no refresh is running. `forget_index` refuses deletion during a refresh.

A walk reads the conversations whose source has changed since the last time, one at a time, and only
holds the index for the length of one conversation's write. So a search that arrives while the index
is being built waits for at most one conversation and answers from what is already in. A first walk
over years of history takes about two minutes on the machine this was written on, and it happens in
the background while the daemon answers.

A refresh replaces each changed conversation in one transaction. Readers see either the old turns or the new turns.
The change marker includes the source path, file list, and source timestamps. SQLite file markers also include the WAL for Agy.
An unreadable store keeps its previous search results and reports an error. An empty path removes that client's results on the next refresh.
`read_chat` reads the current source files, including new continuation files that have not been indexed.
Each turn is limited to 64 KiB. A marker shows where longer text was cut.

## What is left out

Four things, and each of them is a decision rather than an oversight:

- **The harness's own words.** Every one of these agents sends its instructions, its permission
  rules, and the environment to the model as a turn spoken by the user, because to the model that is
  what they are. Indexing them would put the same AGENTS.md in every conversation on the machine, and
  a search for anything in it would answer with the whole machine.
- **The reasoning.** The model's thinking is in all four, it is longer than what it said, and it is
  not anything anybody said to anybody.
- **The pictures.** A tool's output can carry an image as base64, which is not text and is enormous.
- **The subagents, by default.** A subagent's turns are marked, and a search leaves them out unless
  it is asked for them with `sub: true`. There are a great many of them and they are rarely what a
  person means.

## Agy, in particular

Agy keeps each turn as a protobuf message in a blob, and nothing on this machine describes that
message: there is no `.proto` file and no generated code. What the daemon reads was worked out from
the bytes, and the field numbers, and how each was settled, are in `src/source/agy.rs` beside the
reader. A field that is not in that table is skipped rather than guessed at, so a later Agy adding a
field costs nothing, and the two fields that carry what was said are read by number.
