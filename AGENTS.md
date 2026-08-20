# Rules for agents working in this repo

Local MCP servers as small Rust daemons: one daemon per user, reached by any agent through one tiny
relay, with a web surface for configuring it and for looking at its data.

**The principle is elegant simplicity** - work that looks so plain it could almost be dumb, but is
plain on purpose. Anyone can pile up something that works yet is too tangled to extend. The change
worth making is one that makes the code shorter *and* the reasoning behind it easier to state.

## Shape

```
agent --stdio--> mcpcat <name>-<door> --> $XDG_RUNTIME_DIR/mcp-<name>-<door>.sock --> the daemon
Cockpit page ----------------------------> the same socket, directly (no mcpcat)
```

- **One daemon per user**, never per session and never per system. It is a `systemd --user` service
  started by socket activation. Per-session is wrong for concrete reasons: Signal allows a single
  linked device, and an IMAP sync would run once per session instead of once per account. Per-system
  is wrong because the data belongs to one person.
- **Newline-delimited JSON-RPC over a Unix socket.** No Rust code in this repo speaks HTTP.
- **`mcpcat` is necessary only because no MCP client opens a socket.** It does not read the messages
  and it does not change them. Anything we write ourselves connects to the socket directly.
  The specification permits this transport. It says the stdio message format "works unchanged over
  Unix domain sockets", and it tells a custom transport on a byte stream to use that same format.
  But stdio and Streamable HTTP are the only *standard* transports, so a Unix socket is a custom
  transport that a client can support and no client we use does. `mcpcat` supplies the missing part.
  **When a client can open a Unix socket, delete `mcpcat`.**
- **`ncat -U <socket>` does the same work, and `socat -t60` does too.** Both are correct. We keep
  `mcpcat` because it is smaller: 0.6 MB PSS for each connection, against 2.9 MB for `ncat` and 1.3 MB
  for `socat`. That is the measurement below, and the measurement is the argument. Two warnings if
  you use the other programs to examine a daemon: `socat` without `-t` closes the connection after
  0.5 seconds and a slower tool loses its result, and `ncat --no-shutdown` makes the client stop and
  wait forever.
- **A connection is not a session.** The protocol is stateless: a connection carries no conversation
  and no identity, one client may open several, and unrelated work may share one. Nothing is minted and
  nothing is remembered between requests, so the honest figure is `connections`, and that is what the
  status card is called. `sessions` used to name the same number and is gone.
- **`$XDG_RUNTIME_DIR` is `0700`**, so the socket is per-user enforced by the kernel: no token, no
  network route in, nothing to DNS-rebind.

## Rules

- **A backend defines a literal and a function.** A `Tool`, a `Resource`, a `Template`, a `Prompt` -
  each is a `const` and the function behind it, and a backend writes nothing else. If it
  ever genuinely needs more, the bug is in the lib (`mcps/libs`, packaged `mcp`) and the lib gets fixed
  - the backend does not. A backend never writes a handshake, never writes `tools/list`, never
  paginates, never asks which protocol it is serving, and never asks at runtime which door it is being
  called through.
- **A door is an MCP, not a permission level.** A backend declares `Door`s - a socket suffix and the
  tools served on it - and each is its own MCP that `mcpcat` dials by name. Doors do not nest and
  nothing is a superset of anything: an agent registers against the door it should have, and an agent
  that needs two registers twice. The lib has no notion of "admin"; that a door called `admin` is
  where a person configures things is a convention held by backends and by `ui/libs/transport.ts`,
  and nowhere else.
- **A door is not a boundary.** Everything in this uid is the same user, so never design as though a
  door contains anything or protects the user from themself. It shapes what an agent is *offered*,
  which is about keeping a tool list short and sharp, not about defence.
- **What a door is for shows in what it cannot do.** A door with no tool that can touch a network makes
  the rule below structural instead of remembered. Sort tools by what they do to the world, not by who
  you imagine calling them. `Hints` says the same thing on the wire, but a client is told to treat it
  as untrusted, so it never replaces the sorting.
- **Secrets are write-only.** They go in, the daemon uses them, and no method ever returns one - so
  even full socket access cannot exfiltrate one. Storage is the keyring (`secret-tool`). **Never in
  the tree**, not even in `private/`. No passwords, phone numbers or API hashes in committed files.
- **Threads, not async.** Twenty threads at ~8-16 KB resident is not a cost worth a runtime, function
  colouring, `spawn_blocking` around every SQLite call, or stack traces gdb cannot read. Revisit only
  for thousands of concurrent connections, which a per-user daemon will never see.
- **`panic = "abort"` is never set**, and each call is caught: one bad request may not kill the daemon.
  A panic in a tool is that caller's logic error, on a thread that touched no shared state, so it comes
  back as a failed call. Long-lived work (a network connection, a sync loop) runs in a **supervised
  thread that can die and restart alone** - a failure there must never reach the accept loop.
- **A poisoned lock stops the daemon.** That is the opposite case, and the line is drawn where the
  evidence is. A poisoned lock means a thread panicked while holding shared state, so what is behind it
  may be half-written, and Rust gives that signal once. Carrying on with data the language has just told
  us not to trust is how a small fault becomes a strange one an hour later. It is cheap to be strict:
  systemd owns the sockets, they outlive the process, and every client reconnects.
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
- **`cargo test` proves the daemon, never the clients.** The suite drives the real binary over a real
  socket, but with a client of ours, so it cannot see what a third-party client makes of the bytes.
  That is where the real faults have been: a caching field the specification requires and only Claude
  Code noticed was missing, and a client release that stopped probing. **`cargo xtask verify` installs
  each build in turn and asks the real clients**, which is the cheap half - connect, handshake, list,
  no model. Calling a tool stays manual, because it costs tokens and is not deterministic.
- **The UI never reads a backend's SQLite.** The backend owns its schema and serves pages; two
  readers with private assumptions about WAL, `busy_timeout` and half-written rows is the bug family
  above.
- **Large blobs go by path, not base64.** Same uid, same machine - that is what the boundary is for.
- **Never use a wildcard against `~/.config/systemd/user/`.** Other MCP daemons on this machine share
  the `mcp-` prefix in both, several as symlinks into another repo, so `rm ~/.config/systemd/user/mcp-*`
  makes systemd forget eleven live units. Name every file.
- **End of input is not a disconnect.** The reader reaching end of input means the peer will send
  nothing more; it does not mean the peer has gone. A one-shot pipe closes its write half the moment
  the input ends and then waits for the answer, so a reply owed to a half-closed connection is still
  owed. This has been broken once, by treating end of input as a cancellation: every reply was dropped
  and every one-shot command printed nothing.
- **A cancelled request is never spoken of again.** `notifications/cancelled` names a request, and a
  subscription is a request too, so one path ends both. After it, the daemon sends nothing more for
  that request - not the reply, not a parting log record. Nothing interrupts a thread: `Ctx::cancelled`
  tells a long call, and it is the tool's job to stop between steps.
- **A request outlives its connection.** If the caller really goes while a tool is running, the tool
  still runs to completion and its reply is written to a channel nobody reads. Harmless for a cheap
  tool; for a mail sync it means work continues after the requester left. It also means a one-shot
  client (`echo ... | mcpcat x`) can see `connections: 0` in its own status read - the count is correct
  and the connection really had gone.
- **A subscription means someone is watching.** Compute live figures only while a page is subscribed;
  no daemon runs a timer for a page nobody has open. A subscription ends when the client cancels it or
  the connection drops, and the daemon must see both. It also holds no thread and no in-flight slot:
  `subscriptions/listen` registers and returns, so the entry outlives the request that opened it.

## What the lib serves, and why that list stops where it does

**Every MCP feature both Claude Code and OpenCode act on, and nothing else.** The list was settled by
reading what each client actually calls and handles, not by what its schemas can parse:

`ping`; tools, with `title`, `outputSchema`/`structuredContent`, `resource_link` results and behaviour
hints; resources; resource templates; `completion/complete`; prompts; pagination on all four list
methods; `notifications/progress`; `notifications/cancelled`; logging; and resource subscriptions.

Three things are deliberately absent:

- **Sampling, elicitation and roots.** Both clients support them, but they are deprecated, and the two
  eras deliver them by different mechanisms - a server-initiated request in the old one,
  `InputRequiredResult` in the new. A backend could not stay identical across builds, which is the
  property the two targets exist to protect.
- **Icons.** Present in both clients' schemas and rendered by neither.
- **`listChanged` for tools, resources and prompts.** A door's lists are `const` slices, so none of
  them can change while the process lives. Declaring the capability would be a claim the daemon could
  never act on.

**Logging is in, although `2026-07-28` deprecates it.** The stated replacement is stderr, and that
reasoning assumes the client owns the server process and captures it. Here the daemon is a shared
service whose stderr goes to the journal, which the calling agent never sees. Until something replaces
it, `notifications/message` is the only way a running tool can say anything to the agent that called
it, so it stays.

**Resource subscriptions are in, although neither agent client uses them.** OpenCode has no call site
for a subscription and Claude Code's are a method table; the Cockpit page is the only subscriber. It is
the page's whole freshness mechanism, so the feature earns its place there.

## Two protocols, two build targets, one installed

MCP `2026-07-28` removed the `initialize` handshake. Each request now names its own protocol version,
`server/discover` reports what a server speaks, and `subscriptions/listen` replaces
`resources/subscribe`. The daemons build either way, and `cargo xtask install` names which one it built.

| build | dispatcher | serves |
|---|---|---|
| default | `mcps/libs/src/rpc_legacy.rs` | OpenCode, and Claude Code by its fallback |
| `--modern` | `mcps/libs/src/rpc.rs` | Claude Code only |

- **The default is the older protocol, because it is the only build a client here reaches unaided.**
  OpenCode 1.18.19, the latest published version, pins `2025-11-25`: the new protocol ships in the v2
  SDK packages and OpenCode uses v1. Claude Code 2.1.238 implements the new protocol but **sends
  `initialize` and never probes unless `MCP_PROTOCOL_NEGOTIATION=auto` is set** - 2.1.237 probed by
  default, and the release changed it. So `--modern` currently reaches neither client out of the box,
  which is a reason to keep the default where it is, not to hurry. Re-check with `cargo xtask verify`
  rather than trusting this paragraph; that is what it is for.
- **Neither dispatcher asks which protocol a request is using.** The build already decided, so there is
  no era test, no ambiguity about a missing `_meta`, and no branch in the request path.
- **No backend source changes between the two, and no backend may read the feature.** A backend still
  declares a literal and a function. The test suite is the proof: it must pass both ways.
- **When OpenCode ships the v2 SDK, make `modern` the default, then delete `rpc_legacy.rs` and the
  feature.** The trigger is written at the top of that file. This is the same arrangement as `mcpcat`:
  a small piece of code that exists because a client lags, with the condition for its removal recorded
  next to it.

## Measured, so nobody has to argue from intuition

Release build, this machine, 2026-08-20. The perf test in `mcps/demo/tests/daemon.rs` re-measures
the round trip and fails if it regresses past a millisecond.

| | |
|---|---|
| `tools/call` round trip, through the whole path | **46 µs**, and 55 µs on the `--modern` build |
| daemon, idle, two doors open | **2.5 MB** RSS (0.6 MB PSS) |
| `mcpcat`, per open connection | **0.6 MB** PSS (2.3 MB RSS) |
| the same connection through `socat -t60` | 1.3 MB PSS (4.0 MB RSS), 8 libraries |
| the same connection through `ncat -U` | 2.9 MB PSS (7.9 MB RSS), 12 libraries |
| binaries | 0.63 MB a backend, 0.36 MB `mcpcat` |
| for comparison, the sibling repo's daemons | 146 MB and 34 MB (Node), 8-29 MB (Python) |

PSS is the honest column: RSS counts shared library pages, and `ncat` links twelve of them. Those
three rows are why `mcpcat` exists rather than a line of `ncat` in each registration - without them
the question comes back every six months.

The point of the first row is that transport cost is four orders of magnitude below the 10-100 ms of
real work in a tool call, which is why threads-not-async and NDJSON-not-HTTP were never performance
decisions.

## Dependencies

The `mcp` crate has one feature, `modern`, and each backend passes it through so that
`cargo test --workspace --features modern` reaches both. It adds no dependency and no backend reads it.

`mcpcat`: **none**, and that emptiness is now evidence rather than trivia - it is the whole reason
we ship it instead of `ncat`. `mcps/libs` and every backend: **`serde_json`**, and nothing else, and
without its `derive` feature, so `syn` never enters the build. (`#[derive(Debug)]` is fine: it is part
of the compiler and pulls in no crate. The rule is about `serde`'s derives.) Adding anything needs a paragraph *here* saying why, and a lib may never depend
on a backend. `ui/` is the only directory with `node_modules`, and nothing in Rust may depend on it or
need it to run.

## Naming

| thing | form |
|---|---|
| directory | `mcps/<name>/` |
| package | `<name>` - the `mcps/` path already says what it is |
| binary | `<name>d` - so the install directory says which files are daemons and which is `mcpcat` |
| installed to | `~/.local/libexec/mcp/` for a daemon, `~/.local/bin/` for `mcpcat` |
| socket | `$XDG_RUNTIME_DIR/mcp-<name>-<door>.sock`, or `mcp-<name>.sock` for a null-suffix door |
| units | one `.socket` per door, named after it, plus one `mcp-<name>.service` |
| config | `~/.config/mcp-<name>/env` (0600), environment only - there is no config-file parser |

**A daemon never goes on `PATH`; `mcpcat` does.** The two are different things. Nobody starts a daemon
by hand - systemd's `ExecStart` names an absolute path and never consults `PATH` - and a daemon sitting
on `PATH` is one tab-complete away from a second copy of itself, which is the failure this whole design
exists to prevent. `mcpcat` is the opposite case: dialling a door by hand is how you examine a running
daemon, and it is the one thing here a person types.

**An agent registration still names `mcpcat` in full.** An agent started from a desktop session may
have almost no `PATH`, so an absolute path is the one that always works. `PATH` is for the person at
the keyboard, never for a caller.

## Layout

- `mcpcat/` - the stdio-to-socket relay. Not an MCP, hence not under `mcps/`.
- `mcps/libs/` - one crate, packaged `mcp`: the trait, the sockets, every MCP feature in `feature.rs`,
  and one protocol envelope in each of `rpc.rs` and `rpc_legacy.rs`. A second lib makes this a directory
  of crates *then*, not before.
- `mcps/demo/` - one minimal example of every feature. **Copy it to start a backend.**
- `mcps/<name>/` - `src/`, `deploy/` (units + `env.example`), `tests/`. Its views live in `ui/<name>/`.
- `ui/` - one Bun source tree, built into one Cockpit package per MCP. All Cockpit contact lives in
  `ui/libs/transport.ts` and nowhere else, which is what keeps replacing Cockpit cheap.
