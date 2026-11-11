# Open issues

## Codex conversations in compressed files are not indexed

Codex keeps some conversations as `rollout-*.jsonl.zst` instead of `rollout-*.jsonl`.
The Codex reader does not see these files, so search and listing cannot find those conversations.

Evidence, 2026-11-11 (codex-cli 0.167.0):

- `~/.codex/sessions` held 203 `.jsonl` files and 514 `.jsonl.zst` files.
- All files up to 2026-10-31 01:26 were compressed. All files from 2026-10-31 08:21 on were plain.
- The compressed files kept their original modification times.
- `coverage` reported 178 Codex conversations, which matches the plain files only.
- `find_chats` did not find a known Codex conversation from 2026-10-28.
  `zstd -dc` on its file showed the expected `session_meta` line and turns.

Cause: `source/codex.rs`, `sessions`, accepts only files whose extension is `jsonl`.
The extension of `rollout-*.jsonl.zst` is `zst`, so the walk skips the file.

Impact: when a conversation file changes from `.jsonl` to `.jsonl.zst`, the next walk does not find it.
`index.rs` then forgets the conversation, because it treats a conversation that the source no longer has as deleted.
So a conversation that was indexed before is removed, and a search for it returns nothing.
The `coverage` count looks normal, so a person cannot see the loss.

Unknown: which program compressed the files, and when. Codex itself is the likely cause, but this is not verified.

To resolve this issue:

- Read `rollout-*.jsonl.zst` in the Codex reader, with streaming decompression.
- Treat a `.jsonl` file and a `.jsonl.zst` file with the same name as one file.
  Use the plain file if both exist.
- Make sure that the change stamp and the cursor stay valid for compressed files.
  A compressed file is not appended to, so a full read when the stamp changes is sufficient.
- Add a daemon test with a compressed Codex conversation. Include a test for a file that changes from plain to compressed:
  the conversation must stay in the index.
- Check whether the other clients' readers can meet compressed files.
- Check the archive work (`archive.rs`, on the `history-archive` worktree). It copies Codex files as `rollout-*.jsonl`.
- After the fix, run `refresh`. Confirm that `coverage` counts about 700 Codex conversations, and that a search finds the 2026-10-28 conversation.
