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

## Install

```sh
cargo xtask install              # every backend
cargo xtask install botparty     # or just one
cargo xtask status               # what is installed, enabled and running
cargo xtask uninstall botparty   # reverse it
```

That is the whole instruction — nobody should have to remember where things go, and the answers are not
obvious. For the record, what it does:

| what | where | why |
|---|---|---|
| `mcp_shim`, the daemons | `~/.local/libexec/mcp/` | nothing here is meant to be typed, and a daemon on `PATH` is one tab-complete away from starting a second copy of itself |
| units | `~/.config/systemd/user/` | two sockets and one service per backend |
| Cockpit pages | `$XDG_DATA_HOME/cockpit/<backend>/` | built with `bun`, skipped if it is not installed |

It **enables the sockets, not the service**: the first connection starts the daemon, and it may exit when
idle without anything being lost. A backend that must keep running to receive (Signal) adds
`WantedBy=default.target` to its service. Then it prints the exact `claude mcp add` lines.

Two details it gets right that are easy to get wrong by hand. Binaries are replaced by **rename**, since
writing over a running one fails with `ETXTBSY`. And anything already running is **restarted** onto what
was just installed, so what runs is what you built.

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
claude mcp add botparty -- ~/.local/libexec/mcp/mcp_shim botparty

# ...or the admin surface, for setting accounts up from the agent. Register this one only
# when you want it: the everyday socket keeps the model's tool list short, and keeps it
# from wandering into an account change it misread a request for.
claude mcp add botparty-admin -- ~/.local/libexec/mcp/mcp_shim botparty-admin
```

```jsonc
// OpenCode — ~/.config/opencode/opencode.jsonc
"mcp": {
  "botparty": { "type": "local", "command": ["/home/you/.local/libexec/mcp/mcp_shim", "botparty"] }
}
```

```toml
# Codex — ~/.codex/config.toml
[mcp_servers.botparty]
command = "/home/you/.local/libexec/mcp/mcp_shim"
args = ["botparty"]
```

## Poke at it by hand

`mcp_shim` is the debug client — it is a pipe, so anything you write reaches the daemon and anything it
answers comes back:

```sh
S=~/.local/libexec/mcp/mcp_shim
echo '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | $S botparty
echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"guests","arguments":{}}}' \
  | ~/.local/libexec/mcp/mcp_shim botparty
```

For an interactive session, `socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/mcp-botparty.sock` and paste lines.

One thing that looks like a bug and is not: a one-shot pipe closes the connection as soon as its input
ends, so a `mcp://status` read that way can answer `"sessions": 0` — by the time the answer was
computed, the asking connection had already gone. Hold the connection open to see the real count:
`{ printf '%s\n' "$REQUEST"; sleep 2; } | socat - UNIX-CONNECT:…`

## Uninstall

```sh
cargo xtask uninstall            # or name one backend
```

It disables the sockets, removes each file **by name**, drops the Cockpit page, and keeps `mcp_shim` as
long as any backend still needs it. Never by wildcard: other MCP daemons on this machine share the
`mcp-` prefix in `~/.config/systemd/user/`, several as symlinks into another repo, so
`rm ~/.config/systemd/user/mcp-*` would make systemd forget eleven live units. `xtask` derives its file
names from the backends in *this* workspace, so it cannot reach them even if asked to.

Conventions, and the reasoning behind them: [AGENTS.md](AGENTS.md).
