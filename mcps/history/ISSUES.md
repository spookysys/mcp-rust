# Open issues

## Agy's conversation list is not checked while a conversation is in the archive

Agy keeps a row for each conversation in its own `conversation_summaries.db`, which History does not archive.
So Agy can list a conversation whose database left.

Evidence: Agy 1.5.7 resumes a restored conversation (see "Measured on Google Drive" in `DESIGN.md`).
Nobody has looked at the list in Agy's own interface while the conversation was away.

To resolve this issue, open Agy while a conversation is in the archive. Check what the list shows for it,
and what Agy does when you choose it.

## A restored Codex conversation leaves a second file in the archive

Codex 0.167.0 rewrites a restored `rollout-*.jsonl.zst` as `rollout-*.jsonl` when it resumes the conversation.
The archive still holds the `.jsonl.zst` file. When the conversation moves again, the archive holds both files.

Impact: a few stale files in the archive. A new index that reads the archive back reads the conversation twice,
and the second reading replaces the first. Which of the two files it reads last is not defined.

To resolve this issue, decide whether a move removes the archive's older file of the same conversation.
Then test the read back with both files there.

## OpenCode can now import a conversation

`README.md`, `DESIGN.md`, and `archive::restore` say that OpenCode has no import command.
OpenCode 2.2.5 has `opencode session export` and `opencode session import`, which read and write JSON.

Unknown: whether `import` restores a conversation with its children, and whether `opencode --session <id>`
resumes it afterwards. The archive holds one SQLite file per root conversation, not that JSON.

To resolve this issue, export one conversation with `opencode session export`, delete it, import it, and resume it.
If that works, decide whether the archive also keeps the JSON, so `restore_chat` can import it.

## A first run with many conversations takes hours

One move is two `rclone` calls, and each call starts a new `rclone` process and signs in to the remote.
On Google Drive that is 10 to 22 seconds per conversation, whatever its size.
At that rate, a first run with 660 conversations due takes two to three hours. Later runs move a few conversations a day.

Impact: none on correctness. The index does not read new turns into itself while the run lasts, but each search
reads the changed conversations itself.

To resolve this issue, measure whether one `rclone copy` and one `rclone check` for a batch of conversations is
faster. A batch needs a rule for a conversation that changed during the copy.

## An archive run reads its settings once, and the client paths later

`archive::run` reads `archive.json` at its start, lists the destination, and then reads `clients.json` for the plan.
A change to the settings during the listing does not reach that run, but a change to a client path does.

Evidence: on 2026-11-20 a run that started with the archive on at 45 days moved OpenCode conversations
after `set_archive` had turned the archive off, because OpenCode got its path back during the listing.

Impact: turning the archive off does not stop a run that has started. `refresh` does not say so.

To resolve this issue, decide whether `set_archive` with `on: false` cancels the running move, and test it.
