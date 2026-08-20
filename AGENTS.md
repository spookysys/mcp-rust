# Rules for agents working in this repo

Local MCP servers as small Rust daemons: one daemon per user, reached by any agent through one tiny
shim, with a web surface for configuring it and for looking at its data.

**The principle is elegant simplicity** — work that looks so plain it could almost be dumb, but is
plain on purpose. Anyone can pile up something that works yet is too tangled to extend. The change
worth making is one that makes the code shorter *and* the reasoning behind it easier to state.

## Shape

```
agent ──stdio──▶ mcp_shim <name>-<door> ──▶ $XDG_RUNTIME_DIR/mcp-<name>-<door>.sock ──▶ the daemon
Cockpit page ──────────────────────────────▶ the same socket, directly (no shim)
```

- **One daemon per user**, never per session and never per system. It is a `systemd --user` service
  started by socket activation. Per-session is wrong for concrete reasons: Signal allows a single
  linked device, and an IMAP sync would run once per session instead of once per account. Per-system
  is wrong because the data belongs to one person.
- **Newline-delimited JSON-RPC over a Unix socket.** No Rust code in this repo speaks HTTP.
- **`mcp_shim` exists only because no MCP client can dial a socket.** It parses nothing and never
  modifies a byte of the agent's stream. Anything we write ourselves connects to the socket directly.
- **The connection is the session.** There is nothing to mint, and the attached-session count is
  exactly the number of open connections.
- **`$XDG_RUNTIME_DIR` is `0700`**, so the socket is per-user enforced by the kernel: no token, no
  network route in, nothing to DNS-rebind.

## Rules

- **A backend defines a `Tool` literal and a function.** If it ever genuinely needs more than that,
  the bug is in the lib (`mcps/libs`, packaged `mcp`) and the lib gets fixed — the backend does not.
  A backend never writes the handshake, never writes `tools/list`, and never asks at runtime which
  door it is being called through.
- **A door is an MCP, not a permission level.** A backend declares `Door`s — a socket suffix and the
  tools served on it — and each is its own MCP that `mcp_shim` dials by name. Doors do not nest and
  nothing is a superset of anything: an agent registers against the door it should have, and an agent
  that needs two registers twice. The lib has no notion of "admin"; that a door called `admin` is
  where a person configures things is a convention held by backends and by `ui/libs/transport.ts`,
  and nowhere else.
- **A door is not a boundary.** Everything in this uid is the same user, so never design as though a
  door contains anything or protects the user from themself. It shapes what an agent is *offered*,
  which is about keeping a tool list short and sharp, not about defence.
- **What a door is for shows in what it cannot do.** `readonly` earns its name by having no tool that
  can touch a network — the rule below made structural instead of remembered. Sort tools by what they
  do to the world, not by who you imagine calling them.
- **Secrets are write-only.** They go in, the daemon uses them, and no method ever returns one — so
  even full socket access cannot exfiltrate one. Storage is the keyring (`secret-tool`). **Never in
  the tree**, not even in `private/`. No passwords, phone numbers or API hashes in committed files.
- **Threads, not async.** Twenty threads at ~8–16 KB resident is not a cost worth a runtime, function
  colouring, `spawn_blocking` around every SQLite call, or stack traces gdb cannot read. Revisit only
  for thousands of concurrent connections, which a per-user daemon will never see.
- **`panic = "abort"` is never set**, and each request is caught: one bad request may not kill the
  daemon. Long-lived work (a network connection, a sync loop) runs in a **supervised thread that can
  die and restart alone** — a failure there must never reach the accept loop.
- **Offline reads are never gated on the network.** With a local store, only sending and fetching-new
  may fail when the far end is down. Never `await` the network on a read path even to enrich: refresh
  behind the response. Test with the far end **hung**, not merely stopped.
- **Liveness is proven by a protocol round trip**, never by "the process is running". The sibling
  repo ran a proxy whose dead children left it `active` and green for hours.
- **A truncated file passes an existence check.** Three separate daemons over there broke in one day
  from exactly that. Validate content, require the fields that make state usable, and refuse to act
  on a stub rather than acting on it badly.
- **Tests assert the requirement and drive the path production takes.** A test named after the
  implementation protects a bug as faithfully as it protects a feature; two such tests over there
  stayed green all day while the daemon they described could not start.
- **The UI never reads a backend's SQLite.** The backend owns its schema and serves pages; two
  readers with private assumptions about WAL, `busy_timeout` and half-written rows is the bug family
  above.
- **Large blobs go by path, not base64.** Same uid, same machine — that is what the boundary is for.
- **Never use a wildcard against `~/.config/systemd/user/`.** Other MCP daemons on this machine share
  the `mcp-` prefix in both, several as symlinks into another repo, so `rm ~/.config/systemd/user/mcp-*`
  makes systemd forget eleven live units. Name every file.
- **A request outlives its connection.** If the caller disconnects while a tool is running, the tool
  still runs to completion and its reply is written to a channel nobody reads. Harmless for a cheap
  tool; for a mail sync it means work continues after the requester left. This is the second reason
  `notifications/cancelled` lands with the first long-running tool, not later. It also means a one-shot
  client (`echo … | mcp_shim x`) can see `sessions: 0` in its own status read — the count is correct
  and the connection really had gone.
- **A subscription means someone is watching.** Compute live figures only while a page is subscribed;
  no daemon runs a timer for a page nobody has open.

## Measured, so nobody has to argue from intuition

Release build, this machine, 2026-08-19. The perf test in `mcps/botparty/tests/daemon.rs` re-measures
the round trip and fails if it regresses past a millisecond.

| | |
|---|---|
| `tools/call` round trip, through the whole path | **47 µs** |
| daemon, idle, two doors open | **2.6 MB** RSS |
| `mcp_shim`, per agent session | **2.2 MB** RSS |
| binaries | 0.55 MB a backend, 0.36 MB the shim |
| for comparison, the sibling repo's daemons | 146 MB and 34 MB (Node), 8–29 MB (Python) |

The point of the first row is that transport cost is four orders of magnitude below the 10–100 ms of
real work in a tool call, which is why threads-not-async and NDJSON-not-HTTP were never performance
decisions.

## Dependencies

`mcp_shim`: **none**. `mcps/libs` and every backend: **`serde_json`**, and nothing else. No derive, so
no `syn` in the build. Adding anything needs a paragraph *here* saying why, and a lib may never depend
on a backend. `ui/` is the only directory with `node_modules`, and nothing in Rust may depend on it or
need it to run.

## Naming

| thing | form |
|---|---|
| directory | `mcps/<name>/` |
| binary | `<name>` — the `mcps/` path already says what it is |
| installed to | `~/.local/libexec/mcp/` — the daemons and `mcp_shim` alike |
| socket | `$XDG_RUNTIME_DIR/mcp-<name>-<door>.sock`, or `mcp-<name>.sock` for a null-suffix door |
| units | one `.socket` per door, named after it, plus one `mcp-<name>.service` |
| config | `~/.config/mcp-<name>/env` (0600), environment only — there is no config-file parser |

**Nothing this project installs goes on `PATH`.** Every caller already uses an absolute path: systemd's
`ExecStart` never consults `PATH`, and an agent registration names `mcp_shim` in full, because an agent
started from a desktop session may have almost no `PATH`. `mcp_shim` is not an exception — the only
person who types it is someone developing this, which is a personal convenience (make an alias) and not
a property of the software. One rule with no exception beats one rule and a story about why.

## Layout

- `mcp_shim/` — the shim. Not an MCP, hence not under `mcps/`.
- `mcps/libs/` — one crate, packaged `mcp`: the trait, the socket, the dispatcher. A second lib makes
  this a directory of crates *then*, not before.
- `mcps/<name>/` — `src/`, `deploy/` (units + `env.example`), `tests/`. Its views live in `ui/<name>/`.
- `ui/` — one Bun source tree, built into one Cockpit package per MCP. All Cockpit contact lives in
  `ui/libs/transport.ts` and nowhere else, which is what keeps replacing Cockpit cheap.
