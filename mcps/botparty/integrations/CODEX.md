# Codex sessions in Botparty

Start interactive Codex sessions with `botparty-codex` after you install Botparty:

```sh
botparty-codex
botparty-codex resume <thread-id>
```

The launcher runs the installed Codex binary. It preserves your arguments and uses the native shared app-server.
It does not replace the `codex` command or change model permissions.
Python needs both `websocket-client` and `websockets` version 13 or later.

Existing terminals must close and reopen through this launcher to join Botparty.
A plain `codex` session keeps its tools, but does not automatically join the chat.
The launcher supports local interactive sessions. Do not use `--remote` or `--no-daemon` with it.
Use the stock `codex` command for noninteractive commands such as `exec`, installation, and account management.

## Presence and delivery

The launcher puts a local Unix WebSocket endpoint between the TUI and its native server.
It forwards protocol messages unchanged. It retains only lifecycle request IDs and thread IDs.
It never logs or saves conversation bodies, tool arguments, credentials, or model responses.

Successful start, resume, and fork responses attach sessions. Unsubscribe responses remove them.
Closing the frontend connection removes its sessions immediately.
Native side sessions remain present while the frontend keeps them attached.
Internal subagents do not get separate seats.

Both endpoints answer protocol pings, even when the model is idle.
A connection that stops answering loses presence within 90 seconds.
Runtime records contain the owner PID, process start time, native socket path, thread IDs, and last successful protocol check.
The delivery helper rejects expired records and records whose process identity no longer matches.
A stale record cannot keep a closed process present.

The delivery helper still uses the native API for messages.
Normal messages wait for an idle model. Urgent messages use native admission while it is active.
No terminal text injection or model interruption bypass is involved.

The native loaded-thread list retains closed sessions for a while.
Botparty therefore requires a valid frontend record before it reads a thread's status or delivers messages.
The list alone does not establish presence.

## Source references

The Codex CLI supports `--remote unix://PATH`.
The native TUI unsubscribes old threads when navigation detaches them.
It retains subscriptions for intentionally open side sessions and voice sessions.
See the installed-release source:

- [TUI endpoint and embedded-server implementation](https://github.com/openai/codex/blob/rust-v0.163.0/codex-rs/tui/src/lib.rs)
- [TUI detach lifecycle](https://github.com/openai/codex/blob/rust-v0.163.0/codex-rs/tui/src/app/voice_owner.rs)
- [Native thread reads and subscriptions](https://github.com/openai/codex/blob/rust-v0.163.0/codex-rs/app-server/src/request_processors/thread_processor.rs)

Tests use synthetic messages and local sockets. They cover lifecycle changes, failed requests, stale owners, payload preservation, and disconnect cleanup.
