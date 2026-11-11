# Open issues

The intended design: the index keeps every conversation that it has read, for ever.
It grows with each refresh. When a conversation's files move, the index keeps its turns and records where the files are now.
The archive work (`archive.rs`, on the `history-archive` worktree) follows this design for conversations that it moves to the archive.
Several issues below are places where the code does not follow it yet.

## The index forgets conversations whose files disappear

A refresh deletes every conversation that the source no longer lists (`index.rs`, end of `refresh`).
The comment there assumes that a person deleted the conversation, or that the store moved.
The archive work exempts archived conversations. All other vanished conversations are still deleted.

Evidence, 2026-11-11: 514 Codex conversations were compressed to `.jsonl.zst` (see the next issue).
The reader stopped listing them, and the index deleted them. Search and listing no longer found them.

Impact: any change that hides a file from a reader deletes history from the index without a warning.
Examples are a new file format, a renamed file, a changed store path, or a reader bug.
The deleted turns come back only if the source still has them and a reader can read them.

Two more paths lose indexed turns:

- `write` replaces all turns of a conversation with what the source holds now.
  It runs for a new conversation and when a reader reports that a file was rewritten in place.
  If a client shortens or rewrites a file, the turns that the file no longer holds are lost.
- `connect` drops the whole index when the schema version changes, and the next refresh fills it only from the sources.
  The code and the README call the index a cache, but with the archive design it holds history that the local stores do not.

To resolve this issue:

- Never delete a conversation from the index because its files disappeared.
  Mark it as gone from its store, and keep its turns.
- Show that state in search, listing and `read_chat` answers, as an archived conversation shows its archive location.
- When a rewrite reads fewer turns than the index holds, decide whether to keep the old turns. Do not lose them silently.
- Migrate the index on a schema change instead of dropping it.
- Keep explicit deletion as an operation that a person starts, such as "throw the index away".
- Update the README sections "Storage and refreshes" and the module comment in `index.rs`, which describe the index as a cache.
- Add daemon tests: a conversation whose file is removed or renamed stays searchable, and its answer says that it is gone.

## Codex conversations in compressed files are not indexed

Codex keeps some conversations as `rollout-*.jsonl.zst` instead of `rollout-*.jsonl`.
The Codex reader does not see these files. Search, listing, `read_chat` and `continue_command` cannot find those conversations.

Evidence, 2026-11-11 (codex-cli 0.167.0):

- `~/.codex/sessions` held 203 `.jsonl` files and 514 `.jsonl.zst` files.
- All files up to 2026-10-31 01:26 were compressed. All files from 2026-10-31 08:21 on were plain.
- The compressed files kept their original modification times.
- `coverage` reported 178 Codex conversations, which matches the plain files only.
- `find_chats` did not find a known Codex conversation from 2026-10-28.
  `zstd -dc` on its file showed the expected `session_meta` line and turns.

Cause: `source/codex.rs`, `sessions`, accepts only files whose extension is `jsonl`.
The extension of `rollout-*.jsonl.zst` is `zst`, so the walk skips the file.

Impact: when a conversation file changes from `.jsonl` to `.jsonl.zst`, the next refresh does not find it.
Because of the previous issue, the index then deletes the conversation.
The `coverage` count looks normal, so a person cannot see the loss.

The archive is also affected. It gets each conversation's files from the reader (`files_of`).
So it cannot move a compressed conversation to the archive now. After the reader fix, it moves the `.zst` files too.

Unknown:

- Which program compressed the files, and when. Codex itself is the likely cause, but this is not verified.
- Whether `codex resume` can open a compressed conversation. `continue_command` depends on it.

To resolve this issue:

- Read `rollout-*.jsonl.zst` in the Codex reader, with streaming decompression.
  A compressed conversation is then an ordinary local conversation. It needs no special state in the index.
- Treat a `.jsonl` file and a `.jsonl.zst` file with the same name as one file. Use the plain file if both exist.
- Make sure that the change stamp and the cursor stay valid for compressed files.
  A compressed file is not appended to, so a full read when the stamp changes is sufficient.
- Make sure that `read_chat` reads the compressed file and that the archive copies it.
- Add a daemon test with a compressed Codex conversation.
  Include a test for a file that changes from plain to compressed: the conversation must stay in the index.
- Check whether the other clients' readers can meet compressed files.
- After the fix, run `refresh`. Confirm that `coverage` counts about 700 Codex conversations, and that a search finds the 2026-10-28 conversation.

## The index is not refreshed at regular intervals

There is no timer. A refresh runs at daemon start, when a caller calls `refresh`, and after a search when the last refresh finished an hour or more ago (`work.rs`, `index_again_if_due`).
If nobody searches, the index does not change. The part of the sources that is newer than the index (the tail) grows.

Impact: the next search must read a large tail from the sources, and the limits in the next issue then leave parts of it out.
Evidence: on 2026-11-11 one search read 1,236 tail turns from 8 conversations.

A refresh that finds nothing changed only lists the stores and compares stamps, so a short interval is cheap.

To resolve this issue:

- Refresh on a timer, with an interval of minutes, not an hour.
- Keep one refresh at a time, as `begin` does now.
- Measure the duration of a refresh with no changes on the real stores, and choose the interval from that.

Related: `README.md`, "Storage and refreshes", says that a search starts a refresh only when it found a source newer than the index.
The code starts one after any search when the last refresh is an hour old. Correct the README with the fix.

## A search does not always search the whole tail

`reading_now` (`work.rs`) reads the tail with limits, so that a search answers fast:

- at most 12 changed conversations (`FRESH_CHATS`), the newest first;
- at most 2,000 turns (`FRESH_TURNS`);
- no conversation that the index has never read if its files hold more than 32 MiB (`FRESH_BYTES`);
- no conversation that a source rewrote in place since the index read it.

The answer names what was left out, in its `fresh` note. But those turns are not searched, so a search can miss recent text.

To resolve this issue:

- Fix the previous issue first. With regular refreshes, the tail is small, and the limits are rarely reached.
- Then decide whether the limits are still necessary, and measure the cost of a full tail read.
- If a limit stays, keep the note in the answer.

## A search does not read one consistent snapshot

A search reads the index in several separate steps, each on its own connection (`index.rs`, `access`):

1. `known` reads each conversation's cursor and turn count.
2. `reading_now` reads the tail from those cursors.
3. Each index query opens a new connection. `find_chats` runs one query for each search word.

A refresh can commit between these steps. Each step then sees a different version of the index.

- After an append, the result is correct. Duplicate turns are removed by turn number (`search_expression`).
- After a rewrite, the tail turns are numbered for the old version, and the index rows are numbered for the new version.
  The answer can then show a turn twice, or show wrong turn numbers.
- In `find_chats`, different search words can match against different versions.

Impact: rare wrong hits and wrong turn numbers. No crash and no lost data.

To resolve this issue:

- Read the cursors and run all index queries of one search in one read transaction.
  Read the tail while that transaction is open, so the tail starts exactly where that snapshot ends.
- A WAL read transaction does not block the writer, so the refresh keeps its short write transactions.
- Add a test that rewrites a conversation during a search and checks that the turn numbers are correct.
