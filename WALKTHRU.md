# mcp-rust, walked through from scratch

A guided tour of this repository, from "what problem does it solve?" down to the mechanics of each
file. Read it top to bottom once, and you should be able to open any file and know what it is doing
and why.

---

## 1. What this is, and why it exists

`mcp-rust` hosts **local MCP servers as small Rust daemons**. MCP — the Model Context Protocol — is
the way an AI agent gets tools and data. Each of our backends is a daemon: a long-running process that
owns one piece of state and answers tools calls against it.

Why daemons at all, instead of the usual "spawn a server per agent session"? Because of what we want
the state to be. The sibling project this replaces ran a fleet of Node/Python daemons over HTTP,
connected through a proxy, with a shared store — and its failure modes are the motivation for almost
every rule in `AGENTS.md`:

- a proxy whose dead children left it `active` and green for hours;
- three daemons that each "passed an existence check" on a truncated file and then broke the same day;
- tests named after the implementation that stayed green while the daemon they described could not start.

This project redoes the same job in Rust, threads-not-async, sockets-not-HTTP, one process per user,
with the failure modes engineered out rather than managed.

The project has three moving parts:

- `mcps/libs/` (the `mcp` crate) — the **spine** every backend is built on;
- `mcps/botparty`, `mcps/liebefechten` — concrete **backends**;
- `mcp_shim/` — a tiny bridge so agents can reach the daemons;
- `xtask/` — install/uninstall/status as `cargo xtask`; `ui/` — the Cockpit web surface.

---

## 2. The big picture

```
agent ──stdio──▶ mcp_shim <name> ──▶ $XDG_RUNTIME_DIR/mcp-<name>.sock ──▶ the daemon
Cockpit page ──────────────────────▶ the same socket, directly (no shim)
```

Read it left to right:

- An **agent** (Claude Code, OpenCode, Codex, …) speaks MCP over stdio.
- `mcp_shim` is a pure pipe between that stdio and a **Unix socket**. It parses nothing; it just moves
  bytes. (An MCP client can talk stdio or HTTP and nothing else — it cannot dial a Unix socket, so this
  bridge is why any agent can reach any backend.)
- The **daemon** listens on the socket. Everything we write ourselves — the Cockpit page above all —
  connects to that same socket directly, no shim.

Three consequences you'll meet again and again:

1. **One daemon per user.** Not per session (Signal allows one linked device; an IMAP sync should run
   once per account, not once per session) and not per machine (the data is one person's). All agent
   sessions and the page talk to this one process.
2. **The connection is the session.** No tokens, nothing minted; "attached sessions" is just the count
   of open connections.
3. **Per-user by the kernel.** `$XDG_RUNTIME_DIR` is `0700` and ours, so the socket inside it can only
   be reached by this uid. There is no auth of our own, no network route in, nothing to DNS-rebind.

---

## 3. MCP in one short paragraph

MCP here is **newline-delimited JSON-RPC over a Unix socket**. Each message is one JSON object ending
in `\n`. Requests carry an `id`, replies echo it; messages without an `id` are notifications and get
no answer. The relevant methods: `initialize` (version negotiation + handshake), `ping`,
`tools/list`, `tools/call`, and the resource family `resources/list`, `resources/read`,
`resources/subscribe`, `resources/unsubscribe`. That's the whole surface — nothing else is advertised,
so nothing else is answered.

Because the framing is just "lines of JSON", and because both the agent side and the socket side use
the same framing, `mcp_shim` has nothing to translate. That's the entire trick of the whole project:
**no HTTP anywhere in the Rust, and no per-session server.**

---

## 4. How the daemon starts

Two doors, two ways in, both must work.

**systemd's way (what production uses).** The `.socket` units own the listening sockets. A connection
arriving wakes the `.service`, which starts the daemon with the already-open sockets handed over as
file descriptors. So the daemon *never* starts before someone needs it, and may exit when idle without
anything being lost — the sockets outlive the process. "The first connection starts it" is literal.

**By hand (what the tests use).** With no `LISTEN_PID`/`LISTEN_FDS`, the daemon binds the socket paths
itself in `$XDG_RUNTIME_DIR`. Both paths have to keep working, or the shim's error hints would lie —
so the tests exercise the by-hand path and the systemd units exercise the handed-over one.

One subtlety in the systemd handover: the daemon gets **two** sockets (two doors) and must tell them
apart. The order systemd passes file descriptors in is nobody's to assume, so the units name each one
(`FileDescriptorName=everyday` / `admin`) and the daemon reads `LISTEN_FDNAMES`. If it ever receives
more than one descriptor without names, it refuses to start rather than guess.

---

## 5. Two doors: everyday and admin

Each backend listens on two paths:

| socket | tools |
|---|---|
| `mcp-<name>.sock` | the everyday ones |
| `mcp-<name>-admin.sock` | the same, plus admin: live stats, accounts, credentials |

Which door a connection arrived at decides what it may do. This is a deliberate design with three
payoffs:

1. **It's a property of the socket, not a claim in a message.** No handshake of our own layered on top
   of MCP, nothing to forge, nothing to trust.
2. **The two paths can carry different permissions** (they're separate systemd units with their own
   `SocketMode=`).
3. **The shim needs no flag.** `mcp_shim botparty` is the everyday door; `mcp_shim botparty-admin` is
   the admin door. Reached by name like anything else.

The mental model that keeps the design honest: **admin is a mode, not a boundary.** Marking a tool
`.admin()` removes it from everyday connections and the lib refuses to serve it there; an agent
registered against the admin socket seeing it is a *feature*. Everything on the machine is the same
user, so never design as though the admin mode "contains" anything or protects the user from themself.

---

## 6. The spine: `mcps/libs` (the `mcp` crate)

The contract for the whole crate, in one sentence: **a backend implements `Mcp`, declares a
`&'static [Tool]`, and calls `run`; everything else lives here.** If writing a backend ever needs more
than a `Tool` literal and a function, the crate is wrong and the crate gets fixed — that's the rule.

### The trait (`lib.rs`)

```rust
impl Mcp for Botparty {
    const NAME: &'static str = "botparty";        // also the socket + unit names
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    fn tools() -> &'static [Tool] { TOOLS }
    // optional: resources(), status(), instructions()
}
```

`name` is load-bearing: it becomes the socket name and the unit names. `resources()` defaults to empty;
`status()` defaults to `{}` and must stay cheap (it's read on every page refresh); `instructions()` is
optional guidance handed to the model at `initialize`.

### A tool

```rust
Tool::new("join", "Join the party. Everyone else sees you, in every session.",
    || json!({ "type": "object", "properties": { "name": … } , "required": ["name"] }),
    join,
)
```

A `Tool` is a name, a description, a **JSON Schema** for its arguments (`fn() -> Value`), the function
that implements it, and an `admin: bool`. `.admin()` marks a tool admin-only. The schema earns its keep
twice: it's what the agent sees in `tools/list`, and it's what the Cockpit page turns into a
configuration form — so adding a config field means editing a schema in Rust, never HTML.

The call function gets a `Ctx` holding the already-parsed `arguments` (borrowed, not cloned) and an
`admin` flag. Its signature is `fn(&Ctx) -> Result<String, String>` — text for the model, or an error
*for the model to read*.

### The two most important rules of the dispatcher

**A failing tool is a result, not an error.** An `Err` comes back as
`{"content":[{"type":"text","text":…}], "isError":true}` — a *result*, never a JSON-RPC error. The
model is meant to read what went wrong and try something else; a transport-level failure would hide
that from it. And a **panicking** tool is treated the same way: the call runs inside `catch_unwind`,
so a panic becomes a failed call ("see the journal for the backtrace"), never a dead connection. This
is why `panic = "abort"` is deliberately *not* set in `Cargo.toml` — with a per-user daemon shared by
every session and the page, one bad request must not take the whole process down. (The panic hook
still prints to the journal — the failure isn't hidden, it's confined.)

**Admin tools disappear, and the hiding is honest.** On an everyday connection, filter admin tools out
of `tools/list`, and answer a call to one exactly like a call to a nonexistent tool
(`no such tool: X`). Not for secrecy — the mode isn't a boundary — but because that's the truth from
that connection's point of view, and a hint about a tool it can't call helps nobody. Admin tools are
*marked* on admin connections only, via `_meta: {"mcp-rust/admin": true}` in `tools/list` — the daemon
tells the page which tools are the settings, so the page can filter rather than guess. The field is
written only when true, which means only on admin connections: on an everyday socket nothing is admin,
so the field would be ~30 bytes of noise in every context window that lists the tools, and it would
quietly advertise that an admin surface exists.

### Status: the field every backend gets for free

Every backend has a `mcp://status` resource, synthesised by the spine from the backend's `status()`
plus the three fields only the spine can know: `name`, `version`, and `sessions` (the number of
attached connections). A backend calls `changed(STATUS)` when something it shows has moved; subscribed
pages re-read it. Nothing polls.

### The sockets and sessions (`sock.rs`)

- **One thread per connection, one connection per session.** A session's identity, lifetime, and
  isolation are all just this socket.
- **Each request runs in its own thread**, so a sleeping tool never blocks its own connection or any
  other. A session has a single writer thread draining a channel — one `write_all` per message, so two
  answers finishing at once can't interleave, and no lock is ever held across a write.
- **Two hard caps, both "refuse honestly":** a request may not exceed 1 MiB (otherwise a runaway page
  loop turns `read_line` into an OOM), and at most 64 requests may be in flight (beyond that, answer
  with a BUSY error rather than forking ten thousand threads).
- **Stale socket handling:** before binding, try connecting. If something answers, refuse to start —
  a second daemon would split the state this whole design exists to keep single. If nothing answers,
  remove the stale file and bind.
- **Half-close is a promise:** EOF on read means "finish what you owe, then close", never "abort now."
  On teardown, forget the session's subscriptions first, then drop the sender — so an in-flight
  request legitimately keeps the writer alive until it answers.

### Subscriptions (`subs.rs`): "someone is watching"

One entry per live connection holding the sender its writer thread drains; a subscription is a URI on
that entry. `changed(uri)` sends a `notifications/resources/updated` to exactly the connections that
subscribed. No subscribers, no work — the daemon never runs a timer for a page nobody has open. The
registry is a `Vec` because `Vec::new` is `const` (no lazy init, no dependency) and a per-user daemon
has a handful of connections, never thousands. A poisoned lock is shrugged off (worst case: one stale
entry) rather than taken as a reason to die.

---

## 7. The shim: `mcp_shim`

```
stdin ──▶ ──▶ socket        (agent → daemon)
stdout ◀── ◀── socket        (daemon → agent)
```

The shim is two `pump` loops and nothing else. Worth knowing before improving it:

- **It cannot corrupt, reorder, or drop a message**, because it never parses one. And it has no flags —
  which tools a connection may see is decided by *which socket* it reaches.
- **It cannot invent a polite error when the daemon dies mid-call**, and deliberately doesn't try: the
  socket ends, we exit, our stdout closes, and the client fails its pending calls rather than hanging.
  Faking a nicer answer would be lying to the agent.
- **Nothing may ever reach stdout but daemon bytes.** One stray `println!` corrupts the stream.
  Diagnostics go to stderr, which the agent captures and ignores.
- **Exit codes tell the story.** `0` = the agent let go (a clean end; the read half stays open so a
  reply already in flight still arrives). `1` = the daemon vanished under a live session (honest, and
  distinguishable a week later). `2` = a usage error (so a unit can tell a crash from a
  misconfiguration). "The other end went away" (`BrokenPipe`/`ConnectionReset`/`UnexpectedEof`) is an
  ordinary end of session, not an error to report.
- **It never guesses `/run/user/<uid>`.** Without `XDG_RUNTIME_DIR` you're outside a login session; a
  wrong path would fail as "No such file" and hide the real diagnosis. So it resolves names only
  through `XDG_RUNTIME_DIR`, and prints a useful hint when that's missing, plus pointed advice for the
  two common `connect` failures (nothing listening → enable the socket unit; refused → the unit may be
  latched from too many failures, `systemctl --user reset-failed`).
- **Buffering is deliberate.** The chunk is 64 KiB (Linux's default pipe capacity, so a whole reply
  usually moves in one read), and the pump flushes after every chunk — `stdout` is a `LineWriter`, so
  leaving the flush implicit would make latency depend on where newlines fall against a chunk boundary.

---

## 8. The backends

### `botparty` — the proof of "per-user"

A shared guest list, which is the smallest thing that demonstrates why any of this is per-user: a guest
who joins in one session is visible in every other session and on the page at the same time. A
per-session server cannot do that, and that's the whole point.

Tools: `join`, `guests`, `leave` — and two admin ones, chosen deliberately. `set_topic`, because what a
room is *about* is a person's decision, not something an agent should reword because it misread a
sentence; and `clear`, because emptying the room is destructive, so a person may and an agent may not.
It also exposes `mcp://guests` as a push resource; a page that subscribes hears the moment someone
joins or leaves. One implementation subtlety to remember: the tool drops its lock on the guest list
*before* calling `changed()`, because a subscriber's reader may call straight back in — holding the
lock across a notification risks a deadlock.

What it grows into: **a chat room for active agent sessions, with peer-to-peer messages between them
and access to the transcripts of live and inactive sessions.**

### `liebefechten` — the skeleton for the real thing

Nothing yet but a greeting, on purpose: this is the skeleton the real backend grows into — the four
chat networks, mail, and the caption backend, behind one vocabulary rather than four. Its placeholder
tools each exist to prove **one property of the spine**:

- `slow` — sleeps, so a `tools/list` answering instantly while it runs *is* the proof that requests
  are concurrent and replies may come back in any order;
- `fail` — proves a failing tool reaches the model as readable `isError` text, not a dead transport;
- `set_greeting` (admin) — proves the admin split.

Keep them until the real tools replace them; its tests assert the spine's promises, not the
placeholder tools, so they should still hold later.

---

## 9. systemd units and deployment (`xtask`)

Each backend ships three unit files in `deploy/`: two `.socket` units (each naming its door via
`FileDescriptorName=`) and one `.service`. The service `Requires` both sockets so whichever door wakes
the daemon it receives both file descriptors. `ExecStart` uses `%h` (an absolute path — systemd never
consults `PATH`), and `EnvironmentFile` is dashed-optional. `RestartPreventExitStatus=2` — exit 2 is a
usage/config error that retrying can't fix and a restart loop would only hide. There is deliberately
no `[Install]` on the service: the **sockets** are enabled, not it; a backend that must keep running to
*receive* (e.g. Signal) adds `WantedBy=default.target`.

`xtask` is what a Makefile would have been, as a program — because "nobody should have to remember
where things go". `cargo xtask install` builds, places binaries and units, enables the sockets,
restarts anything already running onto the fresh binaries (via `try-restart`, so it never starts
something deliberately stopped), builds the Cockpit pages if `bun` is present, and prints the exact
agent-registration lines. Two correctness details: binaries are replaced by **rename** (writing over a
running one fails `ETXTBSY`; rename is also atomic, so no half-binary), and uninstall **names every
file** — it derives filenames from the backends in *this* workspace, so it cannot touch another
daemon that happens to share the `mcp-` prefix, and it never uses a wildcard.

---

## 10. The web surface (`ui`)

`ui/` is one Bun source tree built into one Cockpit package per backend — only the *output* is split,
so the shared `libs/` are ordinary imports and one typecheck covers everything.

The one rule: **`libs/transport.ts` is the only file that may mention `cockpit`.** Everything above it
sees a `Wire`: send a JSON-RPC message, get messages back. Replacing Cockpit means rewriting that one
file (plus a small server-side WebSocket relay) and no view changes at all. That's why there's no
`cockpit.spawn` (the daemon does everything, never the page) and no `cockpit.file` (configuration goes
through admin tools). What doesn't port: Cockpit's PAM login — a replacement would have to build a
front door, and it would be worse than the system password against an audited codebase.

Two levels of page:

- The **free page**, requiring no UI code at all: a status card plus one form per admin tool, generated
  from that tool's JSON Schema. `liebefechten/main.ts` is the whole of it:
  `page("liebefechten", "Liebefechten")`.
- A **bespoke view**, for what a form can't express — a live list, a message browser, a job log. It's a
  callback that returns a node, so the free part still comes for free (`botparty/main.ts`).

The page opens the backend's **admin** socket because it's a superset and one connection is enough.
The status card *watches* `mcp://status` (the daemon pushes; nothing polls), and the Settings section
filters tools by the daemon's own `_meta` marker rather than guessing. The schema→form maps
`enum`→select, integer/number→number, boolean→checkbox, and `format:"password"` keeps a secret out of
the page's own display — it only ever goes in, never comes back.

---

## 11. Trace one request end to end

The agent asks the `join` tool to add a guest:

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"join","arguments":{"name":"alice"}}}
```

1. The agent writes this to the shim's stdin.
2. `mcp_shim` connects to `$XDG_RUNTIME_DIR/mcp-botparty.sock` (the everyday door) and forwards the
   line unchanged.
3. The daemon's accept loop hands the connection to a session thread, which reads the line, parses it,
   and spawns a request thread that calls `rpc::answer::<Botparty>(…)` with `admin: false` (decided by
   the door).
4. `answer` dispatches to `call_tool`, which finds `join`, builds a `Ctx` over `{"name":"alice"}`, and
   runs it inside `catch_unwind`.
5. `join` locks the guest list, appends `alice`, drops the lock, then calls `changed(guests)` and
   `changed(status)` — so any subscribed page is told right away.
6. The reply is wrapped as a JSON-RPC result and written through the session's single writer thread;
   the shim forwards it to its stdout, where the agent reads it.
7. Because the connection is the everyday door, `tools/list` would never have shown `clear`, and a
   call to it would have answered `no such tool: clear`.

---

## 12. What the tests prove

The test suites all follow the same discipline: **assert the requirement, and drive the path
production takes** — a spawned binary, a real socket, real newline-delimited JSON-RPC. (This is the
response to the sibling repo's tests that stayed green while the daemon couldn't start.)

- `mcps/libs/src/rpc.rs` — drives the dispatcher exactly the way a connection does: notifications are
  not answered; a known protocol version is echoed and an unknown one falls back to ours; an agent
  never sees an admin tool; `tools/list` marks admin tools only on admin connections (absent, not
  false); a hidden tool is refused exactly like a nonexistent one; a failing tool answers the model
  with `isError`; a panicking tool is a failed call and nothing worse; every backend has a status
  resource carrying name/version/sessions; unknown methods are refused, not ignored.
- `mcps/botparty/tests/daemon.rs` — the requirements of the backend: a guest who joins in one
  session is there in another; joining twice is not an error; a subscriber is told when the list
  changes *by somebody else entirely*; a non-subscriber is told nothing; `mcp://status` counts the
  sessions that are really attached (a closed session is not counted as a ghost); the everyday door
  cannot `clear` while the admin door can; a watching page hears about an admin change it didn't make.
  Plus the perf regression guard: a `tools/call` round trip stays under a millisecond.
- `mcps/liebefechten/tests/daemon.rs` — the spine's promises through the skeleton: a fresh connection
  can handshake and call a tool; the admin tool is invisible on the everyday socket, usable on the
  admin one, and its change is visible back on the everyday socket (two doors, one daemon, one state);
  a slow call doesn't block the connection it arrived on; two calls on one connection come back in
  whatever order they finish (ids match request to reply, not order); a failing tool reaches the caller
  as a readable result; a second daemon refuses rather than stealing the socket.
- `mcp_shim/tests/pipe.rs` — drives the real shim binary against a fake daemon (a `UnixListener` in the
  test process — the shim's whole job is moving bytes, so anything on the other end will do): bytes go
  both ways unchanged; nothing of ours is ever added to the stream; a daemon that vanishes mid-session
  ends the shim and says so in its exit code; the agent letting go is a clean exit and the daemon sees
  EOF; a missing socket explains itself; a usage error exits 2 so a unit can tell it from a crash.

---

## 13. Quirks that look like bugs (and are not)

- **A one-shot `echo … | mcp_shim x` can see `"sessions": 0` in its own status read.** The pipe closes
  the connection as soon as the input ends; by the time the daemon computed the count, that connection
  had already gone. The count is correct. Hold the connection open (e.g. `{ printf …; sleep 2; } |
  socat - …`) to see the real number.
- **A request outlives its connection.** Disconnect mid-call and the tool still runs to completion; its
  reply lands on a channel nobody reads. Harmless for a cheap tool; for a mail sync it means real work
  continues after the requester left — the reason `notifications/cancelled` support should land with
  the first long-running tool, not later.
- **The service "may exit when idle".** That's the intended operational model of socket activation, not
  today's code behaviour: the daemon currently runs until stopped. Treat it as forward-looking — the
  sockets outlive the process either way.
- **The daemon can be told apart from a crash by an exit code of 2.** `2` is a usage/config error
  (usage, missing `XDG_RUNTIME_DIR`) that a restart loop would only hide; `RestartPreventExitStatus=2`
  encodes that.

---

## 14. The rules, and why each exists

Most rules in `AGENTS.md` are one-line distillations of an incident in the sibling repo. In short:

- **Liveness is a protocol round trip, not "the process is running"** — a proxy there stayed green for
  hours with dead children.
- **A truncated file passes an existence check** — validate content, refuse to act on a stub.
- **Tests assert the requirement, not the implementation** — a test named after the code protects the
  bug as faithfully as it protects the feature.
- **The UI never reads a backend's SQLite** — the backend owns its schema; two readers with private
  assumptions about WAL and half-written rows is a whole bug family.
- **Never a wildcard in `~/.config/systemd/user/`** — other daemons share the `mcp-` prefix; a wildcard
  makes systemd forget eleven live units.
- **Secrets are write-only and never in the tree** — even full socket access can't exfiltrate one.
- **Large blobs go by path, not base64** — same uid, same machine; that's what the boundary is for.
- **Offline reads are never gated on the network** — only sending and fetching-new may fail when the
  far end is down; test with the far end *hung*, not merely stopped.

And the two meta-rules that govern the code itself: **threads, not async** (transport cost is four
orders of magnitude below real work, so it was never a performance decision), and **elegant
simplicity** — the change worth making is one that makes the code shorter *and* the reasoning easier
to state.

---

## 15. File map

| path | what it is |
|---|---|
| `mcp_shim/src/main.rs` | the pure-pipe bridge agent ↔ socket |
| `mcps/libs/` (crate `mcp`) | the spine: trait, tools, dispatcher, sockets, subscriptions, testing |
| `mcps/libs/src/lib.rs` | `Mcp`, `Tool`, `Resource`, `Ctx`, `Call`, `STATUS`, `run` |
| `mcps/libs/src/rpc.rs` | the one MCP dispatcher (both agent and page connections) |
| `mcps/libs/src/sock.rs` | doors, socket activation handover, one session per connection |
| `mcps/libs/src/subs.rs` | who is connected, who is watching what |
| `mcps/libs/src/testing.rs` | `Daemon`/`Conn` — drive a real binary over a real socket |
| `mcps/botparty/` | shared guest list; the per-user proof; admin tools |
| `mcps/liebefechten/` | skeleton for the real backend; spine-proving tools |
| `xtask/src/main.rs` | install / uninstall / status |
| `ui/` | one Bun tree → one Cockpit package per backend |
| `ui/libs/transport.ts` | the only file that knows Cockpit exists |
| `mcps/<name>/deploy/` | two `.socket` + one `.service` + `env.example` |
