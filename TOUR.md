# mcp-rust, walked through

Read this top to bottom once. After it, you should be able to open any file in the repository and know
what it does and why.

---

## 1. What this is, and why it exists

`mcp-rust` runs local MCP servers as small Rust daemons. MCP, the Model Context Protocol, is how an AI
agent gets tools and data. Each backend here is a daemon: a long-running process that owns one piece of
state and answers tool calls against it.

Why a daemon, rather than a server spawned for each agent session? Because of what the state is. The
project this replaces ran a fleet of Node and Python servers over HTTP, behind a proxy, with a shared
store. Its failures are the reason for most of the rules in `AGENTS.md`:

- a proxy that stayed `active` and green for hours while its children had died;
- three daemons that each passed an existence check on a truncated file and then broke the same day;
- tests named after the implementation that stayed green while the daemon they described could not start.

This project does the same job in Rust: sockets not HTTP, one process per user, with those failures
designed out.

The pieces:

- `mcps/libs/` (the `mcp` crate): the library every backend is built on.
- `examples/demo/`: the backend to copy when you want an example of every feature.
- `examples/hello/`: the backend to copy when tools are all you need.
- `mcpcat/`: a small relay, so an agent can reach a daemon.
- `xtask/`: install, uninstall, status, and verify, as `cargo xtask`.
- `ui/`: the Cockpit web surface.

---

## 2. The shape

```
agent --stdio--> mcpcat <name>-<door> --> $XDG_RUNTIME_DIR/mcp-<name>-<door>.sock --> the daemon
Cockpit page ----------------------------> the same socket, directly (no mcpcat)
```

- An agent speaks MCP over stdio.
- `mcpcat` is a plain pipe between that stdio and a Unix socket. It parses nothing. An MCP client speaks
  stdio or HTTP and cannot dial a Unix socket, so this pipe is how any agent reaches any backend.
- The daemon listens on the socket. Everything we write ourselves, the Cockpit page included, connects to
  the same socket directly, with no `mcpcat` in between.

Three things follow, and you will meet them again:

1. **One daemon per user.** Not per session: Signal allows one linked device, and an IMAP sync should run
   once per account, not once per session. Not per machine: the data is one person's. Every agent session
   and the page talk to this one process.
2. **A connection is not a session.** The protocol is stateless. A connection carries no conversation and
   no identity, one client may open several, and unrelated work may share one. The honest figure is how
   many connections are open, which is what the status card reports.
3. **Per-user by the kernel.** `$XDG_RUNTIME_DIR` is `0700` and yours, so only this uid can reach a socket
   inside it. There is no auth of our own, no network route in, nothing to DNS-rebind.

---

## 3. The protocol framing

MCP here is newline-delimited JSON-RPC over a Unix socket. Each message is one JSON object ending in
`\n`. A request carries an `id`, and its reply echoes it. A message with no `id` is a notification and
gets no reply.

The framing is the same on stdio and on the socket, so `mcpcat` has nothing to translate and only moves
bytes. Because the transport is a Unix socket, there is no HTTP anywhere in the Rust, and no server is
spawned per session.

---

## 4. How the daemon starts

There are two ways in, and both must work.

**systemd (production).** The `.socket` units own the listening sockets. A connection wakes the
`.service`, which starts the daemon with the already-open sockets handed over as file descriptors. So the
daemon never starts before it is needed, and it may exit when idle without losing anything: the sockets
outlive the process.

One subtlety in the handover: the daemon gets one socket per door and must tell them apart. The order
systemd passes descriptors in is not safe to assume, so each unit pins its own name with
`FileDescriptorName=` (`admin`, `main` for a bare door), and the daemon reads `LISTEN_FDNAMES`. That
pinning is generated, not typed, because systemd otherwise names the descriptor after the unit file. The
match must be exact both ways. If the daemon meets a name it does not declare, or a declared door nothing
was passed for, it refuses to start with exit 2, rather than run with a door that silently serves
nothing.

**By hand (tests).** With no `LISTEN_FDS`, the daemon binds the socket paths itself in
`$XDG_RUNTIME_DIR`. Both paths have to keep working, or `mcpcat`'s error messages would mislead. The tests
exercise the by-hand path, and the systemd units exercise the handover.

---

## 5. Doors

A backend declares one or more doors. A door is a socket suffix plus what is served on it, and each door
is its own MCP: `mcpcat` dials it by name, and an agent registers against the one it should have. The demo
declares two:

| socket | serves |
|---|---|
| `mcp-demo.sock` | the note tools, the resources, the template, and the prompt |
| `mcp-demo-admin.sock` | `clear`, plus the resources and template the Cockpit page reads |

The first is a bare door: its suffix is null, so its socket carries no suffix. A backend need not have
one.

A real backend splits its doors by what a tool does to the world. Put everything that can reach a network
behind its own door, and the rule *offline reads are never gated on the network* stops being something to
remember: an agent on the other door cannot reach a network path, because no tool that does is served
there.

Two things keep the design honest:

- **Doors do not nest, and none is a superset of another.** An agent that must read something and change
  it registers both doors. There is no one admin socket that serves everything.
- **A door is not a boundary.** Everything on the machine is one user, so a door never contains anything
  or protects the user from themselves. It shapes what an agent is offered, which is about a short tool
  list, not defence.

The library has no idea what "admin" means. `Door` is a suffix and a few slices; nothing in `mcps/libs`
mentions administration. That a door named `admin` is where a person configures a backend is a convention,
held by the backends and by `ui/libs/transport.ts`, and nowhere else.

---

## 6. The library: `mcps/libs` (the `mcp` crate)

The contract in one sentence: a backend implements `Mcp`, declares its `Door`s, and calls `run`;
everything else is here. If writing a backend ever needs more than a literal and a function, the library
is what we fix.

### The trait (`lib.rs`)

```rust
const MAIN_TOOLS: &[Tool] = &[/* write, read_all, latest, slowly, fails */];
const ADMIN_TOOLS: &[Tool] = &[/* clear */];

const DOORS: &[Door] = &[
    Door::new(None, MAIN_TOOLS)                  // mcp-demo.sock
        .resources(RESOURCES)
        .templates(TEMPLATES)
        .prompts(PROMPTS),
    Door::new(Some("admin"), ADMIN_TOOLS)        // mcp-demo-admin.sock
        .resources(RESOURCES)
        .templates(TEMPLATES),
];

impl Mcp for Demo {
    const NAME: &'static str = "demo";           // the socket and unit stem
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    fn doors() -> &'static [Door] { DOORS }
    // status() and instructions() are optional
}
```

`NAME` becomes the stem of every socket and unit name. A `Door` is a suffix and what it serves. `status()`
returns extra fields for the status card and is read on every page refresh, so keep it cheap.
`instructions()` is an optional note handed to the model with the server's identity. A `Door` may carry
its own with `.instructing(...)`, which is what a backend whose doors serve different work wants: the
note reaches a client per connection, and a connection is to one door.

### A tool

```rust
Tool::new("write", "Add a note to the notebook.",
    || json!({ "type": "object", "properties": { "text": ... }, "required": ["text"] }),
    write,
)
.titled("Write a note")
.doing(Hints::WRITES)
```

A `Tool` is a name, a description, a JSON Schema for its arguments, and the function behind it. The schema
is used twice: a client reads it in `tools/list`, and the Cockpit page builds its form from the same
schema, so a new configuration field is a schema property in Rust, never a line of HTML. `.titled()`
adds a label for a person; the caller still says `write`. `.doing(Hints::...)` says what the tool does to
the world, so a client can decide whether to ask a person first; it is advice, never a boundary.
`.returning()` declares the shape of structured output.

The call function gets a `Ctx` holding the parsed arguments, borrowed rather than copied. It returns
`Result<Out, String>`: an answer for the model, or an error message for the model to read. `Out::Data`
fills `structuredContent`, and `Out::Link` points at a resource instead of inlining it, which is how a
large payload stays out of the reply. While it runs, a call can report progress with `ctx.progress(...)`,
log to its caller with `ctx.log(...)`, and check `ctx.cancelled()`. None of the three costs anything when
the caller did not ask. `Ctx` deliberately does not name the door: a tool that would act differently on
two doors is two tools, each on the door it belongs to.

### The two rules of the dispatcher

**A failing tool is a result, not an error.** An `Err` comes back with `isError` set, never as a JSON-RPC
error, so the model can read what went wrong and try something else. A panicking tool is treated the same
way: the call runs inside `catch_unwind`, so a panic becomes a failed call, not a dead connection. This is
why `panic = "abort"` is deliberately not set: with a per-user daemon shared by every session and the
page, one bad request must not take the whole process down. The exception is a panic that poisons a lock,
which is the next rule down.

**A door is its tool list, so there is no filtering step.** `tools/list` is the door's own tools;
`tools/call` searches the door's own tools. A call to a tool on some other door is answered exactly like a
call to one that exists nowhere (`no such tool: X`), because that is the truth from this connection.

### The sockets (`sock.rs`)

- One thread per connection. A connection's isolation is just this socket.
- Each request runs in its own thread, so a sleeping tool never blocks its own connection or any other.
  One writer thread per connection drains a channel, one `write_all` per message, so two answers finishing
  at once cannot interleave.
- Two limits, both refuse honestly: a request may not exceed 1 MiB, and at most 64 may be in flight at
  once (beyond that, a plain BUSY, rather than spawning threads without bound).
- Before binding a socket, the daemon tries to connect. If something answers, it refuses to start, because
  a second daemon would split the single state this design keeps whole. If nothing answers, it removes the
  stale file and binds.
- End of input is a half-close, not a disconnect: the daemon finishes what it owes, then closes.

### Subscriptions (`subs.rs`)

One registry entry per live connection, holding the channel its writer drains. On the entry sit the
subscriptions it opened and the requests it has in flight. `changed(uri)` sends
`notifications/resources/updated` to exactly the subscriptions that asked for that URI. With no
subscribers, the daemon does no work, so no timer runs for a page nobody has open.

A poisoned lock aborts the daemon, here and in a backend alike. A poison means a panic left state
half-written, and the daemon stops rather than serve from it. A backend gets the same answer from
`mcp::lock`, so there is one policy and not one per lock. Stopping is the loud outcome, which is the one
we want: a bug found is a bug fixed, and a daemon still answering from data it distrusts hides it.

A tool that panics touching nothing shared is still caught and confined, and costs one call. That is most
tool bugs.

### 6a. Two protocols, one built

MCP `2026-07-28` removed the handshake. Each request now names its own version in `_meta`,
`server/discover` reports what the server speaks, and a subscription is a request that stays open.

The daemon builds either way, and you install one. The default is the older protocol, because it is the
only build every client here can use unaided: OpenCode pins `2025-11-25`, and Claude Code 2.1.238 sends
`initialize` unless `MCP_PROTOCOL_NEGOTIATION=auto` is set. `cargo xtask verify` re-checks that against the
clients you have.

Two files, never both compiled: `rpc.rs` is the new protocol and `rpc_legacy.rs` the old one, chosen by
the `modern` feature. Neither asks which protocol a request is using, because the build already decided.
No backend source differs between them, and the test suite proves it by passing both ways. `rpc_legacy.rs`
records the condition for deleting itself.

### 6b. What the library serves

Every MCP feature both Claude Code and OpenCode act on, and nothing else: `ping`; tools, with titles,
structured output, resource links, and behaviour hints; resources; resource templates;
`completion/complete`; prompts; pagination on every list; `notifications/progress`,
`notifications/cancelled`, and logging; resource subscriptions; and `listChanged` for tools, resources
and prompts.

Left out on purpose: sampling, elicitation, and roots (deprecated, and delivered differently by the two
eras, so a backend could not stay identical across builds); icons (in both clients' schemas, rendered by
neither).

A door's tools, resources and prompts may be a `const` slice or asked for on each request -
`Door::asking` and its two partners take a function instead. The lib asks those functions again after
every tool call and sends `list_changed` itself, so a backend never has to remember to announce one.
Templates have no such partner, and that is the protocol's doing rather than a choice: there is no
`templates/list_changed`, so a template list that could change would have no way to say so.

---

## 7. The relay: `mcpcat`

`mcpcat` moves bytes between stdio and a socket, and nothing else.

- It parses no message, so it cannot damage, reorder, or drop one. Which tools a connection sees is
  decided by which socket it reaches.
- If the daemon dies mid-call, `mcpcat` does not invent a polite answer. The socket ends, the process
  exits, stdout closes, and the client fails its pending calls, rather than hanging.
- Nothing but daemon bytes reaches stdout; diagnostics go to stderr.
- Exit codes are the `ncat` exit codes: 0 for a clean end, 1 for a connection the far end reset, 2 for a
  command-line error. This is what lets `mcpcat` replace `ncat -U`.
- It resolves a bare name through `$XDG_RUNTIME_DIR` and never guesses `/run/user/<uid>`. It accepts `-U`,
  so a command written for `ncat` works here too.

Why keep our own program? Because it is smaller: 0.5 MB PSS per connection, against 1.3 MB for `socat` and
2.9 MB for `ncat`. That difference in size is why we keep it. When a client can open a Unix socket, delete
`mcpcat`.

---

## 8. The backends: `demo` and `hello`

`examples/demo/src/main.rs` is one minimal example of every feature the library serves. Its state is a
notebook, a `Mutex<Vec<String>>`, kept deliberately trivial so the storage never distracts from the
features it shows. What each part shows:

| | shows |
|---|---|
| `write` | the ordinary tool: read arguments, do the work, answer with text |
| `read_all` | structured output that fits a declared schema |
| `latest` | a resource link, instead of copying the note into the answer |
| `slowly` | progress, logging, and noticing a cancellation |
| `fails` | a failure reaching the model as a readable result |
| `clear` | a destructive tool kept on the admin door |
| `mcp://notes` | a resource a page subscribes to |
| `mcp://note/{id}` | a template: one URI shape for many resources, with completion |
| `review` | a prompt, picked by a person, with completion |

`examples/hello/src/main.rs` is the other end of the range: three tools over two doors, and no other feature.
`greet` and `uptime` are on the bare door, `set_greeting` on the admin door. The two doors share one
daemon and one `Mutex<String>`, so what a person sets on `mcp-hello-admin.sock` is what an agent on
`mcp-hello.sock` reads next. `hello` declares no resource, template, prompt, `status` field, or
instructions, because the library has a default for each. `mcp://status` is served anyway, because every
door gets it. Its tests assert exactly that: the lists a client asks for come back empty, not as an error.

---

## 9. Deployment (`xtask`)

A backend ships one `.service` in `deploy/` and no `.socket` units. `cargo xtask install` runs the
daemon with `--doors`, and writes one `.socket` unit per door plus the service's `Requires=` from the
answer. So a door is named once, in `const DOORS`, and the units cannot fall behind the code. The service
requires every socket, so whichever door wakes the daemon, it receives the whole set.
`RestartPreventExitStatus=2` stops a restart loop on a misconfiguration. There is no `[Install]` on the
service: the sockets are enabled, not it.

`cargo xtask install` builds, places the binaries and units, enables the sockets, restarts anything
already running onto the fresh binaries, builds the Cockpit pages if `bun` is present, and prints the
registration lines. Two correctness details: it replaces a binary by renaming over it, because writing
over a running one fails `ETXTBSY`, and uninstall names every file it removes, matching
`mcp-<name>` exactly, so it can never touch another `mcp-` daemon on the machine. An install also removes
a unit left behind by a door that has since been deleted from the code.

---

## 10. The web surface (`ui`)

`ui/` is one Bun source tree, built into one Cockpit package per backend. The one rule:
`libs/transport.ts` is the only file that names Cockpit. Everything above it sees a `Wire`: send a message,
get messages back. Replacing Cockpit means rewriting that one file and no views.

A backend gets a free page with no UI code: a status card, plus one form per tool on the admin door, each
built from that tool's JSON Schema. For what a form cannot express, a bespoke view is a callback that
returns a node. The status card watches `mcp://status` and redraws when the daemon pushes; nothing polls.
The client in `libs/mcp.ts` probes, exactly as Claude Code does, so one page works against either build.

---

## 11. One request, end to end

An agent calls `write` to add a note:

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"write","arguments":{"text":"buy milk"}}}
```

1. The agent writes the line to `mcpcat`'s stdin.
2. `mcpcat` forwards it, unchanged, to `$XDG_RUNTIME_DIR/mcp-demo.sock`.
3. The daemon's accept loop hands the connection to its own thread, which reads the line and spawns a
   request thread. The thread runs `answer` with the `Door` that socket belongs to.
4. `answer` records the request as in flight, builds the channel back to the caller, and calls
   `tools_call`, which finds `write`, builds a `Ctx`, and runs it inside `catch_unwind`.
5. `write` locks the notebook, appends the note, drops the lock, then calls `changed(...)` for the notebook
   and the status, so any subscribed page hears at once.
6. `answer` takes the request off the in-flight list. Had the caller cancelled meanwhile, the reply would
   be dropped here.
7. The reply is written through the connection's single writer thread, and `mcpcat` forwards it to stdout.
8. Because the connection came in on the bare door, `clear` is not in its tool list, so a call to `clear`
   would answer `no such tool: clear`.

---

## 12. Testing

The suite runs once per build, and passing both ways is the proof that a backend's source is the same
whichever protocol carries it:

```sh
cargo test --workspace
cargo test --workspace --features modern
```

- `mcps/libs/src/feature.rs`: unit tests for template matching, pagination, and structured output.
- `examples/demo/tests/daemon.rs`: integration tests driving the real binary over a real socket, covering
  shared state, subscriptions, cancellation, the half-close, and a round-trip time under a millisecond.
- `examples/hello/tests/daemon.rs`: the same, for the tools-only backend, asserting the empty lists come back
  as lists and the two doors do not share their tools.
- `mcpcat/tests/pipe.rs`: the relay's byte passthrough, its exit codes, and its argument parsing.
- `xtask/src/main.rs`: the parsers that read `claude mcp list` and `opencode mcp list`.
- `cargo xtask verify`: the real clients, against each build.

`cargo test` drives the daemon with a client of ours, so it cannot see what a third-party client makes of
the bytes. That is where the real faults have been, and `cargo xtask verify` is what closes the gap.

---

## 13. Behaviours that look wrong and are not

- **`connections: 0` from a one-shot pipe.** `echo ... | mcpcat demo` closes its write half the moment the
  input ends, so the asking connection can be gone by the time `mcp://status` counts. The count is
  correct; the connection really had gone.
- **A running request outlives its connection.** If a caller leaves while a tool runs, the tool still runs
  to completion and its reply is written to a channel nobody reads. A long tool should check
  `ctx.cancelled()` between steps.
- **Exit code 2.** A configuration error, such as a door the sockets and the daemon disagree about.
  `RestartPreventExitStatus=2` keeps it from looping, because a restart cannot fix it.

---

## 14. Repository map

| path | what it is |
|---|---|
| `mcpcat/src/main.rs` | the stdio-to-socket relay |
| `mcps/libs/src/lib.rs` | the trait and the types: `Mcp`, `Door`, `Tool`, `Resource`, `Template`, `Prompt`, `Ctx`, `Out` |
| `mcps/libs/src/feature.rs` | every MCP method, written once for both protocols |
| `mcps/libs/src/rpc.rs` | the envelope for MCP `2026-07-28` (`--modern`) |
| `mcps/libs/src/rpc_legacy.rs` | the envelope for the `initialize` era (default) |
| `mcps/libs/src/sock.rs` | socket activation, the accept loops, and the per-connection threads |
| `mcps/libs/src/subs.rs` | the connection registry, subscriptions, and in-flight requests |
| `mcps/libs/src/testing.rs` | the test harness that drives a daemon over a socket |
| `examples/demo/` | the backend with an example of every feature |
| `examples/hello/` | the tools-only backend, over a bare door and an admin door |
| `xtask/src/main.rs` | install, uninstall, status, and verify |
| `ui/libs/transport.ts` | the Cockpit boundary |
| `mcps/<name>/deploy/` | the systemd `.service`; the `.socket` units are generated |

The reasoning behind the conventions is in [AGENTS.md](AGENTS.md).
