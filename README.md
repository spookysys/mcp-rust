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
install -m755 target/release/botparty target/release/mcp_shim ~/.local/bin/
install -m644 mcps/botparty/deploy/mcp-botparty.{socket,service} ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now mcp-botparty.socket
```

The **socket** is enabled, not the service: the first connection starts the daemon, and it may exit when
idle without anything being lost. A backend that must keep running to receive (Signal) also enables its
service.

## Register it with an agent

```sh
# Claude Code
claude mcp add botparty -- ~/.local/bin/mcp_shim botparty

# ...with the admin tools too, for setting accounts up from the agent
claude mcp add botparty-admin -- ~/.local/bin/mcp_shim --admin botparty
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

```sh
socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/mcp-botparty.sock
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"socat","version":"0"}}}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
```

Conventions, and the reasoning behind them: [AGENTS.md](AGENTS.md).
