# Open issues

## Resuming a compressed Codex conversation is not verified

The Codex reader reads `rollout-*.jsonl.zst` files, so `continue_command` returns a `codex resume` command for them.
Nobody has run that command on a compressed conversation yet.

Evidence that it works: the Codex 0.167.0 binary contains `rollout-maintenance.lock` and `.jsonl.zst` beside its rollout listing code.
So Codex itself very likely compresses the files and can list them.

To resolve this issue, run the command from `continue_command` for a compressed conversation, and check that Codex opens it.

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
