# mcp-rust

Local MCP servers as small Rust daemons. One daemon per user, shared by every agent session, reached
over a Unix socket. No HTTP anywhere in the Rust; the web surface is a Cockpit page that talks to the
same socket.

```
agent ──stdio──▶ mcp_shim [--admin] <name> ──▶ $XDG_RUNTIME_DIR/mcp-<name>.sock ──▶ the daemon
Cockpit page ──────────────────────────────▶ the same socket, directly
```

## Build

```sh
cargo build --release          # binaries land in target/release/
cargo test
```

## Install one backend

```sh
install -d ~/.local/bin ~/.local/libexec/mcp
install -m755 target/release/mcp_shim ~/.local/bin/          # you run this one
install -m755 target/release/botparty ~/.local/libexec/mcp/  # systemd runs this one
install -m644 mcps/botparty/deploy/*.socket mcps/botparty/deploy/*.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now mcp-botparty.socket mcp-botparty-admin.socket
```

**Daemons go in `libexec`, not `bin`**, and the test is what an *accidental* invocation does. Typing
`botparty` binds two sockets and becomes a service, so one stray tab-complete gets you a second daemon
fighting over the same paths. Typing `mcp_shim` prints usage and exits. `PATH` is for programs whose
accidental invocation is harmless.

Nothing needs the daemons on `PATH` anyway: `ExecStart` takes an absolute path and never consults it,
and agent registrations name `mcp_shim` by absolute path too — an agent launched from a desktop session
may have almost no `PATH`, so a bare name there is a gamble. `mcp_shim` is in `bin` for one reason: you
type it.

The **sockets** are enabled, not the service: the first connection starts the daemon, and it may exit
when idle without anything being lost. A backend that must keep running to receive (Signal) also enables
its service.

Each backend listens on two paths, and which one a connection arrives at decides what it may do:

| socket | tools |
|---|---|
| `mcp-<name>.sock` | the everyday ones |
| `mcp-<name>-admin.sock` | the same, plus admin: live stats, accounts, credentials |

Two paths rather than one flag, so the two surfaces can be given different permissions — and so the shim
needs no option: the admin surface is reached by name like anything else.

## Register it with an agent

```sh
# Claude Code
claude mcp add botparty -- ~/.local/bin/mcp_shim botparty

# ...or the admin surface, for setting accounts up from the agent. Register this one only
# when you want it: the everyday socket keeps the model's tool list short, and keeps it
# from wandering into an account change it misread a request for.
claude mcp add botparty-admin -- ~/.local/bin/mcp_shim botparty-admin
```

```jsonc
// OpenCode — ~/.config/opencode/opencode.jsonc
"mcp": {
  "botparty": { "type": "local", "command": ["/home/you/.local/bin/mcp_shim", "botparty"] }
}
```

```toml
# Codex — ~/.codex/config.toml
[mcp_servers.botparty]
command = "/home/you/.local/bin/mcp_shim"
args = ["botparty"]
```

## Poke at it by hand

`mcp_shim` is the debug client — it is a pipe, so anything you write reaches the daemon and anything it
answers comes back:

```sh
echo '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | mcp_shim botparty
echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"guests","arguments":{}}}' \
  | mcp_shim botparty
```

For an interactive session, `socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/mcp-botparty.sock` and paste lines.

One thing that looks like a bug and is not: a one-shot pipe closes the connection as soon as its input
ends, so a `mcp://status` read that way can answer `"sessions": 0` — by the time the answer was
computed, the asking connection had already gone. Hold the connection open to see the real count:
`{ printf '%s\n' "$REQUEST"; sleep 2; } | socat - UNIX-CONNECT:…`

## Uninstall

Name every file. **Do not use a wildcard in `~/.config/systemd/user/`** — other MCP daemons on the same
machine share the `mcp-` prefix there, often as symlinks, and a wildcard makes systemd forget all of them.

```sh
systemctl --user disable --now mcp-botparty.socket mcp-botparty-admin.socket
rm ~/.config/systemd/user/mcp-botparty.socket \
   ~/.config/systemd/user/mcp-botparty-admin.socket \
   ~/.config/systemd/user/mcp-botparty.service
rm ~/.local/libexec/mcp/botparty
systemctl --user daemon-reload
```

Conventions, and the reasoning behind them: [AGENTS.md](AGENTS.md).
