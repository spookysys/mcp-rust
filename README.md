# mcp-rust

Small Rust daemons that serve MCP to every agent on this machine at once. One daemon per user; every
agent session and the web page talk to the same Unix socket. No Rust process speaks HTTP — the only
web thing is a Cockpit page, and it dials the same socket as everyone else.

```
agent ──stdio──▶ mcp_shim <name> ──▶ $XDG_RUNTIME_DIR/mcp-<name>.sock ──▶ the daemon
Cockpit page ──────────────────────▶ the same socket, directly
```

## Build

```sh
cargo build --release     # binaries appear in target/release/
cargo test
```

## Install

```sh
cargo xtask install               # everything, or name one backend
cargo xtask status                # installed? enabled? running?
cargo xtask uninstall <backend>   # reverse it, file by file
```

`xtask` exists so nobody has to remember where this goes; `install` is the whole instruction. It moves
things to three places, none of them `PATH`:

| what | where | why |
|---|---|---|
| `mcp_shim` + the daemons | `~/.local/libexec/mcp/` | nothing here is meant to be typed; a daemon on `PATH` is a stray tab-complete away from a second copy of itself |
| systemd units | `~/.config/systemd/user/` | two sockets + one service per backend |
| Cockpit pages | `$XDG_DATA_HOME/cockpit/<backend>/` | built with `bun`; skipped if bun is missing |

Then install **enables the sockets, not the service** — the first connection starts the daemon, and it
is free to exit when idle with nothing lost (a backend that must keep receiving — Signal — adds
`WantedBy=default.target`). Finally it prints the exact `claude mcp add` lines, so registration is
copy-paste. Two details it gets right by hand: binaries are replaced with a **rename** (writing over a
running process fails `ETXTBSY`), and what is already running is **restarted** onto what was just
installed — so what runs is what you built.

Every backend has two doors, and the door you enter decides what you may do:

| socket | tools |
|---|---|
| `mcp-<name>.sock` | the everyday ones |
| `mcp-<name>-admin.sock` | the same, plus admin: live stats, accounts, credentials |

Two paths instead of one flag buys two things: the surfaces can carry different permissions, and the
shim still needs no option — the admin surface is just another name (`mcp_shim <name>-admin`).

## Tell an agent about it

```sh
# Claude Code
claude mcp add botparty -- ~/.local/libexec/mcp/mcp_shim botparty

# The admin door, only if you want it — the everyday one keeps the model's tool list short and keeps
# it out of account changes it might misread.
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

## Talk to it by hand

`mcp_shim` is also the debug client: everything you pipe in reaches the daemon, everything it answers
comes back out.

```sh
S=~/.local/libexec/mcp/mcp_shim
echo '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | $S botparty
echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"guests","arguments":{}}}' \
  | ~/.local/libexec/mcp/mcp_shim botparty
```

For something interactive, `socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/mcp-botparty.sock` and paste lines.

A quirk that is correct, not a bug: a one-shot pipe (`echo … | mcp_shim x`) disconnects the moment the
input ends, so a `mcp://status` read through it can answer `"sessions": 0` — by the time the answer was
computed, the asking connection was already gone. Keep the connection open to see the real count:
`{ printf '%s\n' "$REQUEST"; sleep 2; } | socat - UNIX-CONNECT:…`

## Uninstall

```sh
cargo xtask uninstall <backend>
```

It disables the sockets, removes every file **by name**, drops the Cockpit page, and keeps `mcp_shim`
as long as any leftover backend reaches through it. Never a wildcard: other MCP daemons on this
machine share the `mcp-` prefix in `~/.config/systemd/user/` (several as symlinks into another repo),
so a wildcard would make systemd forget eleven live units. `xtask` names files from the backends in
*this* workspace, so it cannot touch them even asked to.

The reasoning behind the conventions is in [AGENTS.md](AGENTS.md).
