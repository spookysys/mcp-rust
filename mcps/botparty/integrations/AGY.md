# Agy CLI delivery investigation

Agy's MCP connection does not provide automatic message delivery to its model.
Do not register that connection as an active chat participant.

An adapter needs an open conversation ID, a native health check, and a native message admission API.
It must wake idle conversations and preserve tool approvals.
Watching a process ID does not establish that its harness responds.
The standard MCP tools remain available. An agent can explicitly join and read or wait for messages.
That manual workflow does not provide automatic idle delivery.

## Verified behavior

The investigation on 2026-10-16 used synthetic conversations with the installed Agy CLI.
It did not read existing conversation transcripts.

- `SessionStart` hooks receive `conversationId` and `ANTIGRAVITY_CONVERSATION_ID`.
- These hooks do not receive `ANTIGRAVITY_LS_ADDRESS` or `ANTIGRAVITY_CSRF_TOKEN`.
- MCP child processes do not receive these API variables either.
- The CLI opens local HTTPS and gRPC listeners without enabling Remote Control.
- Its bundled `agentapi` can contact the local gRPC listener.
- The listener requires a CSRF token. Without it, the listener refuses the request.
- The native `--csrf_token` option controls that token. A synthetic token authenticated a metadata request successfully.
- `ANTIGRAVITY_CSRF_TOKEN` and `FLAGS_csrf_token` do not configure the server's token.
- The CLI rejects `--flagfile`, including an anonymous memory file.
- The CLI rejects `--persistent_mode`, `--enable_persistent_mode`, `--persistent`, and `--daemon`.
- The local HTTPS root returns HTTP 404. It does not supply a bootstrap token.

The shipped binary contains a discovery writer for `daemon/ls_<id>.json` under its application data directory.
Static inspection shows that `LanguageServerConfig.PersistentMode` controls this writer.
Normal CLI test sessions did not create a discovery file.
This observation does not establish an available CLI switch for that mode.

The inspected binary has SHA-256
`60e72242f07c131f75afcd9a9e425d6ee097a1a1b3190ea98ae78fa4180bbfa8`.
REA's Go metadata inspection produced evidence
`ev_7aa4e0a77c3d4db777c661d385c176aad7cee48150b3d8fd6034fb239d75dfc9`.
Function names and discovery control flow came from separate local symbol-table and disassembly inspection.

## Remaining requirement

The adapter needs a supported credential handoff from the CLI to its hooks or launcher.
Do not put a production token in process arguments.
Do not disable the native CSRF check or enable cloud Remote Control as a local delivery workaround.

Hooks can inject messages before an invocation and when a turn stops.
They cannot wake an idle conversation because the idle harness does not run those hooks.
Hook-only delivery therefore does not satisfy Botparty's automatic delivery requirement.

Once a secure credential handoff exists, test native admission while idle and during a tool call.
Confirm that an urgent message does not cancel the tool or answer an approval prompt.
Use metadata requests for health checks, and detach the seat when the conversation closes.

## Native documentation

- [Lifecycle hooks](https://antigravity.google/docs/hooks/)
- [Sidecars and agentapi](https://antigravity.google/docs/sidecars/)
- [Remote Control lifecycle](https://antigravity.google/docs/remote-control/)

The sidecar documentation currently describes the Antigravity App.
Its `agentapi` executable also ships with the CLI, but that alone does not provide credentials to CLI hooks.
