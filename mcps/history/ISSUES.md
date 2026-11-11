# Open issues

The intended design: the index keeps every conversation that it has read, for ever.
It grows with each refresh. When a conversation's files move, the index keeps its turns and records where the files are now.
The archive (`archive.rs`) follows this design for conversations that it moves to the archive.
Several issues below are places where the code does not follow it yet.

## The index forgets conversations whose files disappear

A refresh deletes every conversation that the source no longer lists (`index.rs`, end of `refresh`).
The comment there assumes that a person deleted the conversation, or that the store moved.
The archive work exempts archived conversations. All other vanished conversations are still deleted.

Evidence, 2026-11-11: Codex had compressed 514 conversation files to `.jsonl.zst`.
The Codex reader read only `.jsonl` files then, so it stopped listing them, and the index deleted them.
Search and listing no longer found them. The reader now reads compressed files, but the next change of this kind deletes history again.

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

## Resuming a compressed Codex conversation is not verified

The Codex reader reads `rollout-*.jsonl.zst` files, so `continue_command` returns a `codex resume` command for them.
Nobody has run that command on a compressed conversation yet.

Evidence that it works: the Codex 0.167.0 binary contains `rollout-maintenance.lock` and `.jsonl.zst` beside its rollout listing code.
So Codex itself very likely compresses the files and can list them.

To resolve this issue, run the command from `continue_command` for a compressed conversation, and check that Codex opens it.

## The index is not refreshed at regular intervals

There is no timer. A refresh runs at daemon start, when a caller calls `refresh`, and after a search when the last refresh finished an hour or more ago (`work.rs`, `index_again_if_due`).
If nobody searches, the index does not change. The part of the sources that is newer than the index (the tail) grows.

Impact: the next search must read a large tail from the sources, and the limits in the next issue then leave parts of it out.
Evidence: on 2026-11-11 one search read 1,236 tail turns from 8 conversations.

A refresh that finds nothing changed only lists the stores and compares stamps, so a short interval is cheap.
A search lists every store too, to find its tail.

Measured 2026-11-11, release build:

- Codex alone (688 conversations): a refresh with no changes took 0.1 s, and a search took 0.07 s.
  The Codex reader keeps each file's head by the file's stamp, so a listing reads only changed files.
  Without that, a listing read the head of every file, which took about 3 s with the compressed files.
- The installed daemon with all four stores: a search took about 1 s. The other readers do not keep heads.
  Measure each reader's listing, and give it the same treatment where it is slow.

To resolve this issue:

- Refresh on a timer, with an interval of minutes, not an hour.
- Keep one refresh at a time, as `begin` does now.
- Measure the duration of a refresh with no changes on all four real stores, and choose the interval from that.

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

## The archive is not verified against a real destination

The daemon tests move conversations to a local folder. Nothing has moved to Google Drive yet.

Unknown:

- How long one `rclone` call takes on Google Drive. One call may take 30 minutes (`RCLONE_LIMIT` in `archive.rs`).
- Whether `codex resume <id>` finds a restored rollout.
- Whether Agy still lists a conversation whose database left. Agy keeps a row for it in its own
  `conversation_summaries.db`, which History does not archive.

To resolve this issue:

- With the person's yes, move one or two old conversations of each client to the real destination.
  Measure the time, and check the files there.
- Restore one Codex and one Agy conversation, then resume each in its client.
- Look at Agy's conversation list while a conversation is in the archive.
- Set `RCLONE_LIMIT` from the measured time, and record the results here.
