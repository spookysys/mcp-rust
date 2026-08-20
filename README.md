# mcp-rust

Small Rust daemons that serve MCP to every agent on this machine at once. One daemon per user; every
agent session and the web page talk to the same Unix socket. No Rust process speaks HTTP - the only
web thing is a Cockpit page, and it dials the same socket as everyone else.

```
agent --stdio--> mcpcat <name>-<door> --> $XDG_RUNTIME_DIR/mcp-<name>-<door>.sock --> the daemon
Cockpit page ----------------------> the same socket, directly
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
| the daemons (`demod`, and yours) | `~/.local/libexec/mcp/` | nobody starts one by hand, and a daemon on `PATH` is a stray tab-complete away from a second copy of itself |
| `mcpcat` | `~/.local/bin/` | the one thing here you *do* type: dialling a door by hand is how you examine a daemon |
| systemd units | `~/.config/systemd/user/` | one socket per door + one service per backend |
| Cockpit pages | `$XDG_DATA_HOME/cockpit/<backend>/` | built with `bun`; skipped if bun is missing |

Then install **enables the sockets, not the service** - the first connection starts the daemon, and it
is free to exit when idle with nothing lost (a backend that must keep receiving - Signal - adds
`WantedBy=default.target`). Finally it prints the exact `claude mcp add` lines, so registration is
copy-paste. Two details it gets right by hand: binaries are replaced with a **rename** (writing over a
running process fails `ETXTBSY`), and what is already running is **restarted** onto what was just
installed - so what runs is what you built.

### Which protocol it speaks

MCP `2026-07-28` replaced the `initialize` handshake with per-request metadata. The daemons build
either way and you install one:

```sh
cargo xtask install            # the initialize era - every client here can use this
cargo xtask install --modern   # MCP 2026-07-28 - Claude Code only, until OpenCode catches up
```

The default is the older protocol because it is the only build every client on this machine can use:
OpenCode pins `2025-11-25`. Claude Code implements the new one, but 2.1.238 sends `initialize` unless
`MCP_PROTOCOL_NEGOTIATION=auto` is set. `install` prints which build it made and who can use it, and
`cargo xtask verify` asks the clients themselves. **No backend source differs between the two**, and the
test suite proves it by passing both ways.

### Doors

A backend serves one or more **doors**, and each door is its own MCP: a socket, and the things declared
on it. The demo has two:

| socket | serves |
|---|---|
| `mcp-demo.sock` | the everyday tools, the resources, the template and the prompt |
| `mcp-demo-admin.sock` | the knobs a person turns, and what the Cockpit page opens |

Doors do not nest, and none is a superset of another. You register an agent against the door it should
have; an agent that needs two registers twice. That buys three things: each tool list stays short and
sharp, the sockets can carry different permissions, and `mcpcat` still needs no option, since a door
is just another name (`mcpcat <name>-<door>`).

Sorting tools by what they do to the world is what earns the design. A door with no tool that can reach
a network makes *offline reads are never gated on the network* structural instead of remembered: an
agent there **cannot** touch a network path, because nothing that does is served to it.

## Tell an agent about it

`mcpcat` connects a client's stdio to a door's socket. It does the same work as `ncat -U <socket>`,
but it is smaller. A client can start a program, and no client we use can open a socket, so this
program is the missing part.

```sh
# Claude Code - one line per door you want that agent to have.
claude mcp add demo -- ~/.local/bin/mcpcat demo

# The admin door, only if you want it - leaving it out keeps the model's tool list short and keeps it
# out of settings it might misread.
claude mcp add demo-admin -- ~/.local/bin/mcpcat demo-admin
```

```jsonc
// OpenCode - ~/.config/opencode/opencode.jsonc
"mcp": {
  "demo": { "type": "local", "command": ["/home/you/.local/bin/mcpcat", "demo"] }
}
```

```toml
# Codex - ~/.codex/config.toml
[mcp_servers.demo]
command = "/home/you/.local/bin/mcpcat"
args = ["demo"]
```

## Check it against the real clients

```sh
cargo xtask verify
```

`cargo test` drives the daemon with a client of its own. It cannot tell you what Claude Code or
OpenCode make of the bytes, and that is where the faults have been. `verify` installs each build in
turn, waits for a protocol round trip, and asks both clients about every door:

```
     build           client    door        expected                     saw
ok   initialize era  claude    demo        connects                     connected
ok   initialize era  opencode  demo        connects                     connected
ok   MCP 2026-07-28  claude    demo        connects                     connected
ok   MCP 2026-07-28  opencode  demo        refuses, naming our version  refused - MCP error -32601: ...
```

It restores the default build when it finishes. It only runs the checks that need no model, so it
costs nothing but a few minutes. A client that is not installed is skipped; OpenCode's servers live in
your own configuration, so `verify` reads it and never writes to it.

## Talk to it by hand

`mcpcat` is also the debug client: everything you pipe in reaches the daemon, everything it answers
comes back out.

```sh
echo '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | mcpcat demo
echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"write","arguments":{"text":"buy milk"}}}' \
  | mcpcat demo
```

Stock tools do the same thing, and `mcpcat -U <socket>` accepts the `ncat` spelling so a command
written for one works with the other:

```sh
S=$XDG_RUNTIME_DIR/mcp-demo.sock
echo '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | ncat -U "$S"
echo '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | socat -t60 STDIO "UNIX-CONNECT:$S"
```

Give `socat` the `-t60` option. Without it, `socat` closes the connection 0.5 seconds after the input
ends, and a tool that operates for more time than that loses its result. Do not use the `ncat
--no-shutdown` option: the daemon then never sees the end of the input, and the command stops and
waits. For an interactive session, use `socat -t60 - UNIX-CONNECT:$S` and type lines into it.

A quirk that is correct, not a bug: a one-shot pipe (`echo ... | mcpcat x`) disconnects the moment the
input ends, so a `mcp://status` read through it can answer `"connections": 0` - by the time the answer
was computed, the asking connection was already gone. Keep the connection open to see the real count:
`{ printf '%s\n' "$REQUEST"; sleep 2; } | socat - UNIX-CONNECT:...`

## Uninstall

```sh
cargo xtask uninstall <backend>
```

It disables the sockets, removes every file **by name**, drops the Cockpit page, and keeps `mcpcat`
as long as any leftover backend reaches through it. Never a wildcard: other MCP daemons on this
machine share the `mcp-` prefix in `~/.config/systemd/user/` (several as symlinks into another repo),
so a wildcard would make systemd forget eleven live units. `xtask` names files from the backends in
*this* workspace, so it cannot touch them even asked to.

The reasoning behind the conventions is in [AGENTS.md](AGENTS.md).
