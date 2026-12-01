# A tour of mcp-rust

This file walks through the repository once, part by part. It says what each piece does and why we
built it that way. The rules we follow when we change the code are in [AGENTS.md](AGENTS.md); this
file is the guided read.

---

## 1. What this is

`mcp-rust` runs local MCP servers as small Rust daemons. MCP, the Model Context Protocol, is how an AI
agent gets tools and data. Each backend here is a daemon: a long-running process that owns one piece of
state and answers tool calls against it.

We run a daemon per user, rather than a server per agent session, because of what the state is. A mail
account belongs to one person, and so does a calendar. Agent sessions share the same daemon.
Systemd starts it on the first connection. The framework has no idle-exit timer.

The pieces:

- `mcps/libs/` (the `mcp` crate): the framework every backend is built on.
- `mcps/<backend>/`: the installed backends, listed in the [README](README.md). Each
  has a `README.md` of its own.
- `mcp-remote/`: a stdio program that connects an agent to an MCP server on another machine. It is
  not a daemon.
- `net/`: TLS, HTTP/1.1, and the date and zone code the backends share. It knows nothing of MCP.
- `mcps/examples/demo/`: the backend to copy when you want an example of every feature.
- `mcps/examples/hello/`: the backend to copy when tools are all you need.
- `xtask/`: install, uninstall, status, and verify, as `cargo xtask`.
- `ui/`: the Cockpit web surface.

---

## 2. The shape

```
Claude Code 1 ----> ncat -U ---.
Claude Code 2 ----> ncat -U ---+--------> mcp-imap.sock -----.
OpenCode      ----> ncat -U ---+                             |
Zed           ----> ncat -U ---'                             |
                                                             +----> imapd   (one per user, started
Cockpit page ----------------> mcp-imap-admin.sock ----------'               on the first connection)
```

- An agent speaks MCP over stdio. Its client starts `ncat -U` on a socket, and each door of each
  backend has a socket of its own in `$XDG_RUNTIME_DIR`: `mcp-imap.sock`, `mcp-imap-admin.sock`.
- `ncat -U` is a plain pipe between that stdio and a Unix socket. It parses nothing. The MCP clients
  we use speak stdio or HTTP and do not dial a Unix socket, so this pipe is the missing part.
- The daemon listens on every one of its sockets. Everything we write ourselves connects to a socket
  directly, with no `ncat` in between; the Cockpit page connects to the admin door.

Three properties of this shape come up again and again:

1. **One daemon per user.** Every agent session and the Cockpit page talk to the same process.
2. **A connection is not a session.** MCP is stateless here: a connection carries no conversation and
   no identity, one client may open several, and unrelated work may share one. So the figure the
   status card reports is `connections`, the thing we can actually count. Botparty assigns its own seats through `join`.
3. **Per-user by the kernel.** `$XDG_RUNTIME_DIR` is `0700` and belongs to the user, so only that uid
   can reach a socket inside it. We add no auth of our own, and there is no network route in.

---

## 3. The protocol framing

MCP here is newline-delimited JSON-RPC over a Unix socket. Each message is one JSON object ending in
`\n`. A request carries an `id`, and its reply echoes it. A message with no `id` is a notification and
gets no reply.

The framing is the same on stdio and on the socket, so `ncat` has nothing to translate and only moves
bytes.

---

## 4. How the daemon starts

There are two ways in, and we keep both working.

**systemd.** The `.socket` units own the listening sockets. A connection wakes the `.service`, which
starts the daemon with the already-open sockets handed over as file descriptors. The daemon starts when
it is needed. The sockets outlive the process, so a later connection can start it again.

One detail in the handover took care to get right. The daemon receives one socket per door and has to
tell them apart, and the order systemd passes descriptors in is not something we wanted to depend on.
So each unit pins its descriptor's name with `FileDescriptorName=`, and the daemon reads
`LISTEN_FDNAMES`. The units are generated (section 9), so the two sides cannot drift. When the daemon
meets a name it does not declare, or misses one it does, it refuses to start with exit 2. We prefer
that to running with a door that silently serves nothing.

**By hand.** With no `LISTEN_FDS` in the environment, the daemon binds the socket paths itself in
`$XDG_RUNTIME_DIR`. The tests use this path, and the systemd units exercise the handover.

---

## 5. Doors

A backend declares one or more doors. A door is a socket suffix plus what is served on it, and each
door is its own MCP with a socket of its own, and an agent registers against the one it should have.
The demo declares two:

| socket | serves |
|---|---|
| `mcp-demo.sock` | the note tools, the resources, the template, and the prompt |
| `mcp-demo-admin.sock` | `clear`, plus the resources and template the Cockpit page reads |

The first is a bare door: its suffix is null, so its socket carries no suffix. A backend need not have
one.

We sort tools onto doors by what they do to the world. With every network-reaching tool on its own
door, the rule *offline reads are never gated on the network* holds by construction: an agent on the
other door has no tool that opens a connection.

Two decisions shape the design:

- **Doors do not nest, and none is a superset of another.** An agent that needs two doors registers
  twice. We chose this over one all-serving socket because it keeps each tool list short and lets the
  sockets carry different permissions.
- **A door is not a boundary.** Everything in one uid is one user, so we never treat a door as a
  container, or as protection of the user from themselves. A door shapes what an agent is offered.

The framework has no idea what "admin" means. `Door` is a suffix and a few slices. That a door named
`admin` is where a person configures a backend is a convention, held by the backends and by
`ui/libs/transport.ts`, and nowhere else.

---

## 6. The framework: `mcps/libs` (the `mcp` crate)

The contract: a backend implements `Mcp`, declares its `Door`s, and calls `run`; everything else is
here. When writing a backend needs more than a literal and a function, we extend the framework rather
than the backend.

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

`NAME` becomes the stem of every socket and unit name. A `Door` is a suffix and what it serves.
`status()` returns extra fields for the status card and is read on every page refresh, so it has to be
cheap. `instructions()` is an optional note handed to the model with the server's identity. A `Door`
may carry its own with `.instructing(...)`, for a backend whose doors serve different work: the note
reaches a client per connection, and a connection is to one door.

### A tool

```rust
Tool::new("write", "Add a note to the notebook.",
    || json!({ "type": "object", "properties": { "text": ... }, "required": ["text"] }),
    write,
)
.titled("Write a note")
.doing(Hints::WRITES)
```

A `Tool` is a name, a description, a JSON Schema for its arguments, and the function behind it. The
schema is used twice: a client reads it in `tools/list`, and the Cockpit page builds its form from the
same schema. A new configuration field is a schema property in Rust, never a line of HTML. `.titled()`
adds a label for a person; the caller still says `write`. `.doing(Hints::...)` says what the tool does
to the world, so a client can decide whether to ask a person first; the specification tells clients to
treat it as advice, so we do not lean on it for anything. `.returning()` declares the shape of
structured output.

The call function gets a `Ctx` holding the parsed arguments. It returns `Result<Out, String>`: an
answer for the model, or an error message for the model to read. `Out::Data` fills
`structuredContent`, and `Out::Link` points at a resource instead of inlining it, which keeps a large
payload out of the reply. While it runs, a call can report progress with `ctx.progress(...)`, log to
its caller with `ctx.log(...)`, and check `ctx.cancelled()`. None of the three costs anything when the
caller did not ask. `Ctx` does not name the door on purpose: a tool that would act differently on two
doors is better written as two tools, each on the door it belongs to.

### Two decisions in the dispatcher

**A failing tool is a result, not an error.** An `Err` comes back with `isError` set, never as a
JSON-RPC error, so the model can read what went wrong and try something else. A panicking tool is
treated the same way: the call runs inside `catch_unwind`, and a panic becomes a failed call rather
than a dead connection. This is why we do not set `panic = "abort"`: the daemon is shared by every
session and the page, and one bad request should cost one call. The exception is a panic that poisons
a lock; see section 6 under subscriptions.

**A door is its tool list.** `tools/list` returns the door's own tools, and `tools/call` searches the
same list. A call to a tool on some other door is answered like a call to a tool that exists nowhere
(`no such tool: X`), because from this connection that is accurate.

### The sockets (`sock.rs`)

- One thread per connection.
- Each request runs in its own thread, so a slow tool does not block its connection or any other. One
  writer thread per connection drains a channel, one `write_all` per message, so two answers finishing
  at once cannot interleave.
- Two limits, both refused in the open: a request may not exceed 1 MiB, and at most 64 may be in
  flight at once. Beyond that the daemon answers BUSY rather than spawning threads without bound.
- Before binding a socket, the daemon tries to connect to it. If something answers, it refuses to
  start: a second daemon would split state we mean to keep in one place. If nothing answers, it
  removes the stale file and binds.
- End of input is a half-close, not a disconnect. The daemon finishes what it owes, then closes.

### Subscriptions (`subs.rs`)

One registry entry per live connection, holding the channel its writer drains. On the entry sit the
subscriptions it opened and the requests it has in flight. `changed(uri)` sends
`notifications/resources/updated` to exactly the subscriptions that asked for that URI. With no
subscribers there is no work, so no timer runs for a page nobody has open.

A poisoned lock stops the daemon, here and in a backend alike. A poison flag means a panic left shared
state half-written, and we would rather stop than keep answering from data Rust has told us not to
trust. A backend gets the same policy from `mcp::lock`, so there is one policy and not one per lock. A
panic that touches nothing shared is the other case, and the common one: it is caught and costs one
call.

### 6a. Two protocols, one built

MCP `2026-07-28` removed the handshake. Each request now names its own version in `_meta`,
`server/discover` reports what the server speaks, and a subscription is a request that stays open.

The daemon builds either way, and you install one:

```sh
cargo xtask install            # the initialize era - every client we tested can use this
cargo xtask install --modern   # MCP 2026-07-28
```

We default to the older protocol because it is the
one every client we tested can use unaided. As tested on 2026-08-21, OpenCode pinned `2025-11-25`,
and Claude Code sent `initialize` unless `MCP_PROTOCOL_NEGOTIATION=auto` was set;
[AGENTS.md](AGENTS.md#two-protocols-two-build-targets-one-installed) has the versions.
`cargo xtask verify` re-checks that against the clients you have installed, which a sentence in
this file cannot.

Two files, never both compiled: `rpc.rs` is the new protocol and `rpc_legacy.rs` the old one, chosen
by the `modern` feature. Neither asks which protocol a request is using, because the build already
decided. No backend source differs between them, and the test suite passes both ways, which is the
check. `rpc_legacy.rs` records the condition for deleting itself.

### 6b. What the framework serves

Every MCP feature both Claude Code and OpenCode act on, and nothing else: `ping`; tools, with titles,
structured output, resource links, and behaviour hints; resources; resource templates;
`completion/complete`; prompts; pagination on every list; `notifications/progress`,
`notifications/cancelled`, and logging; resource subscriptions; and `listChanged` for tools, resources
and prompts.

We left out sampling, elicitation, and roots: they are deprecated, and the two protocol eras deliver
them by different mechanisms, so a backend that used them could not stay identical across the two
builds. We also left out icons, which are in both clients' schemas and rendered by neither.

A door's tools, resources and prompts may be a `const` slice or asked for on each request -
`Door::asking` and its two partners take a function instead. The framework asks those functions again
after every tool call and sends `list_changed` itself, so a backend does not have to remember to
announce a change. Templates have no such partner because the protocol has no
`templates/list_changed`: a template list that changed would have no way to say so.

---

## 7. The relay: `ncat -U`

`ncat -U <socket>` moves bytes between stdio and a socket, and nothing else. We use a stock program
here and write none of our own.

- It parses no message, so it cannot damage, reorder, or drop one. Which tools a connection sees is
  decided by which socket it reaches.
- At the end of the input it closes its write half and waits for the daemon's replies, with no time
  limit. Never give it `--no-shutdown`: the daemon then never sees the end, and the client waits.
- If the daemon dies mid-call, the socket ends, `ncat` exits, stdout closes, and the client fails its
  pending calls.

`ncat` is also the debug client. Everything you pipe in reaches the daemon, and everything it
answers comes back out:

```sh
echo '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | ncat -U $XDG_RUNTIME_DIR/mcp-imap.sock
```

If you use `socat` for this, give it `-t60`: without it, `socat` closes the connection 0.5 seconds
after the input ends, and a tool that takes longer loses its result. Section 13 explains why such a
one-shot call can read `"connections": 0`.

We had our own relay, `mcpcat`, for its size: 0.5 MB PSS per open connection, against 2.9 MB for
`ncat`. We removed it, because a few megabytes cost less than a program to keep. `socat -t60` is
smaller, at 1.3 MB, but its `-t` limit drops the reply of a one-shot call that takes longer. When a
client can open a Unix socket, the relay goes away.

---

## 8. The examples: `demo` and `hello`

`mcps/examples/demo/src/main.rs` is one minimal example of every feature the framework serves. Its state is a
notebook, a `Mutex<Vec<String>>`, kept trivial so the storage does not distract from the features.
What each part shows:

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

`mcps/examples/hello/src/main.rs` is the other end of the range: three tools over two doors, and no other
feature. `greet` and `uptime` are on the bare door, `set_greeting` on the admin door. The two doors
share one daemon and one `Mutex<String>`, so what a person sets on `mcp-hello-admin.sock` is what an
agent on `mcp-hello.sock` reads next. `hello` declares no resource, template, prompt, `status` field,
or instructions, because the framework has a default for each. `mcp://status` is served anyway, because
every door gets it. Its tests assert exactly that: the lists a client asks for come back empty, not as
an error.

---

## 9. Deployment (`xtask`)

A backend ships one `.service` in `deploy/` and no `.socket` units. `cargo xtask install` runs the
daemon with `--doors`, and writes one `.socket` unit per door plus the service's `Requires=` from the
answer. A door is named once, in `const DOORS`, and the units cannot fall behind the code. The service
requires every socket, so whichever door wakes the daemon, it receives the whole set.
`RestartPreventExitStatus=2` stops a restart loop on a misconfiguration. There is no `[Install]` on
the service: the sockets are enabled, not it.

`cargo xtask install` builds, places the binaries and units, enables the sockets, restarts anything
already running onto the fresh binaries, builds the Cockpit pages if `bun` is present, and prints the
registration lines. Two details it is careful about: it replaces a binary by renaming over it, because
writing over a running one fails `ETXTBSY`; and uninstall names every file it removes, matching
`mcp-<name>` exactly, so it does not touch another `mcp-` daemon's units. An install also removes a
unit left behind by a door that has since been deleted from the code.

---

## 10. The web surface (`ui`)

`ui/` is one Bun source tree, built into one Cockpit package per backend. One rule holds the boundary:
`libs/transport.ts` is the only file that names Cockpit. Everything above it sees a `Wire`: send a
message, get messages back. Replacing Cockpit would mean rewriting that one file and no views.

A backend gets a page with no UI code of its own. A status card shows what `mcp://status` reports. A
list of records in it, such as `accounts`, gets a panel: a dropdown of the records, and the tools
named for one, `add_account`, `update_account`, `test_account`, `remove_account`, placed as the form
behind "New", the form behind a picked record, and the buttons beside the dropdown. Every other tool
is a form built from its JSON Schema, under the heading the backend gave it with `Tool::grouped`. A
form starts at what the status reports under the same names and sends what changed. At the foot, a
closed fold lists every door with its handshake, tools, resources and prompts, as the agent sees them.
[ui/README.md](ui/README.md) has the details.

Botparty adds a separate chat window, subscribed to `mcp://party` on its admin door.
History adds source settings and index controls. Its settings use the admin door; refreshes use the bare door.

The status card watches `mcp://status` and redraws when the daemon pushes; nothing polls. The client
in `libs/mcp.ts` probes for the protocol the way Claude Code does, so one page works against either
build.

---

## 11. One request, end to end

An agent calls `write` to add a note:

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"write","arguments":{"text":"buy milk"}}}
```

1. The agent writes the line to `ncat`'s stdin.
2. `ncat` forwards it, unchanged, to `$XDG_RUNTIME_DIR/mcp-demo.sock`.
3. The daemon's accept loop hands the connection to its own thread, which reads the line and spawns a
   request thread. The thread runs `answer` with the `Door` that socket belongs to.
4. `answer` records the request as in flight, builds the channel back to the caller, and calls
   `tools_call`, which finds `write`, builds a `Ctx`, and runs it inside `catch_unwind`.
5. `write` locks the notebook, appends the note, drops the lock, then calls `changed(...)` for the
   notebook and the status, so any subscribed page hears at once.
6. `answer` takes the request off the in-flight list. Had the caller cancelled meanwhile, the reply
   would be dropped here.
7. The reply is written through the connection's single writer thread, and `ncat` forwards it to
   stdout.
8. The connection came in on the bare door, so `clear` is not in its tool list, and a call to `clear`
   answers `no such tool: clear`.

---

## 12. Testing

The suite runs once per build. Passing both ways is the check that a backend's source is the same
whichever protocol carries it:

```sh
cargo test --workspace
cargo test --workspace --features modern
```

- `mcps/libs/src/feature.rs`: unit tests for template matching, pagination, and structured output.
- `mcps/examples/demo/tests/daemon.rs`: integration tests driving the real binary over a real socket:
  shared state, subscriptions, cancellation, the half-close, and a round-trip time under a
  millisecond.
- `mcps/examples/hello/tests/daemon.rs`: the same for the tools-only backend, asserting the empty lists
  come back as lists and the two doors do not share their tools.
- `mcps/botparty/tests/daemon.rs`: room delivery, PMs, Human messages, presence, and storage recovery.
- `mcps/history/tests/daemon.rs`: synthetic client stores, searches, refreshes, continuation files, and index permissions.
- `xtask/src/main.rs`: the parsers that read `claude mcp list` and `opencode mcp list`.
- `cargo xtask verify`: the real clients, against each build.

`cargo test` drives the daemon with a client of ours, so it cannot see what a third-party client makes
of the bytes. The faults we have actually shipped were of that kind, and `cargo xtask verify` is what
checks this boundary. A failed or omitted client check remains unverified. The check of OpenCode 2 does not work yet; [mcps/botparty/ISSUES.md](mcps/botparty/ISSUES.md) has the evidence and the steps to resolve it. Claude registrations use a temporary project and are removed afterwards, and OpenCode receives a temporary configuration file.

---

## 13. Behaviours that look wrong and are not

- **`connections: 0` from a one-shot pipe.** `echo ... | ncat -U <socket>` closes its write half the moment
  the input ends, so the asking connection can be gone by the time `mcp://status` counts. The count is
  correct; the connection really had gone.
- **A running request outlives its connection.** If a caller leaves while a tool runs, the tool still
  runs to completion and its reply is written to a channel nobody reads. A long tool checks
  `ctx.cancelled()` between steps.
- **Exit code 2.** A configuration error, such as a door the sockets and the daemon disagree about.
  `RestartPreventExitStatus=2` keeps it from looping, because a restart cannot fix it.

---

## 14. Repository map

| path | what it is |
|---|---|
| `mcps/libs/src/lib.rs` | the trait and the types: `Mcp`, `Door`, `Tool`, `Resource`, `Template`, `Prompt`, `Ctx`, `Out` |
| `mcps/libs/src/feature.rs` | every MCP method, written once for both protocols |
| `mcps/libs/src/rpc.rs` | the envelope for MCP `2026-07-28` (`--modern`) |
| `mcps/libs/src/rpc_legacy.rs` | the envelope for the `initialize` era (default) |
| `mcps/libs/src/sock.rs` | socket activation, the accept loops, and the per-connection threads |
| `mcps/libs/src/subs.rs` | the connection registry, subscriptions, and in-flight requests |
| `mcps/libs/src/testing.rs` | the test harness that drives a daemon over a socket |
| `mcps/libs/src/xdg.rs`, `store.rs`, `secret.rs` | the directories, the settings files, and the keyring |
| `mcps/imap/` | mail: `imap.rs` and `smtp.rs` speak the protocols, `mail.rs` and `mime.rs` read messages, `tools.rs` and `admin.rs` are the two doors |
| `mcps/caldav/` | calendar: `dav.rs` speaks CalDAV, `ical.rs` reads and writes iCalendar, `tools.rs` is both doors |
| `mcps/gdrive/` | Google Drive and Sheets: `api.rs` is the nine requests, `tools.rs` is both doors |
| `mcps/bowser/` | Chrome and the apps built on it: `chrome.rs` starts and stops a program, `cdp.rs` and `ws.rs` speak the DevTools Protocol, `snapshot.rs` writes a page out, `act.rs` clicks and types, `config.rs` holds the programs and their tabs |
| `mcps/botparty/` | local agent chat, connection-bound seats, and retained room events |
| `mcps/history/` | client history readers, a searchable SQLite index that keeps every conversation it read, and the optional archive |
| `mcps/teamup/` | Teamup calendar requests and settings |
| `mcp-remote/` | the stdio port of the npm `mcp-remote`: `target.rs` reads the command line, `remote.rs` speaks both transports, `oauth.rs` signs in |
| `net/src/` | `tls.rs`, `http.rs`, `date.rs`, `tz.rs`: the network and the clock, with no MCP in them |
| `mcps/examples/demo/` | the backend with an example of every feature |
| `mcps/examples/hello/` | the tools-only backend, over a bare door and an admin door |
| `xtask/src/main.rs` | install, uninstall, status, and verify |
| `ui/libs/transport.ts` | the Cockpit boundary |
| `ui/libs/page.ts`, `form.ts`, `doors.ts` | the free page, the schema-to-form, and the developers' fold |
| `ui/<name>/`, `ui/examples/<name>/` | one Cockpit package each, mirroring `mcps/` and `examples/` |
| `mcps/<name>/deploy/` | the systemd `.service`; the `.socket` units are generated |

The reasoning behind the conventions is in [AGENTS.md](AGENTS.md).
