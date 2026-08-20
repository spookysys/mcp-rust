# mcp-rust, walked through from scratch

A guided tour of this repository, from "what problem does it solve?" down to the mechanics of each
file. Read it top to bottom once, and you should be able to open any file and know what it is doing
and why.

---

## 1. What this is, and why it exists

`mcp-rust` hosts **local MCP servers as small Rust daemons**. MCP - the Model Context Protocol - is
the way an AI agent gets tools and data. Each of our backends is a daemon: a long-running process that
owns one piece of state and answers tools calls against it.

Why daemons at all, instead of the usual "spawn a server per agent session"? Because of what we want
the state to be. The sibling project this replaces ran a fleet of Node/Python daemons over HTTP,
connected through a proxy, with a shared store - and its failure modes are the motivation for almost
every rule in `AGENTS.md`:

- a proxy whose dead children left it `active` and green for hours;
- three daemons that each "passed an existence check" on a truncated file and then broke the same day;
- tests named after the implementation that stayed green while the daemon they described could not start.

This project redoes the same job in Rust, threads-not-async, sockets-not-HTTP, one process per user,
with the failure modes engineered out rather than managed.

The project has three moving parts:

- `mcps/libs/` (the `mcp` crate) - the **spine** every backend is built on;
- `mcps/demo` - the **backend** to copy: one minimal example of every feature;
- `mcpcat/` - a tiny relay so agents can reach the daemons;
- `xtask/` - install/uninstall/status as `cargo xtask`; `ui/` - the Cockpit web surface.

---

## 2. The big picture

```
agent --stdio--> mcpcat <name>-<door> --> $XDG_RUNTIME_DIR/mcp-<name>-<door>.sock --> the daemon
Cockpit page ----------------------> the same socket, directly (no mcpcat)
```

Read it left to right:

- An **agent** (Claude Code, OpenCode, Codex, ...) speaks MCP over stdio.
- `mcpcat` is a pure pipe between that stdio and a **Unix socket**. It parses nothing; it just moves
  bytes. (An MCP client can talk stdio or HTTP and nothing else - it cannot dial a Unix socket, so this
  bridge is why any agent can reach any backend.)
- The **daemon** listens on the socket. Everything we write ourselves - the Cockpit page above all -
  connects to that same socket directly, no mcpcat.

Three consequences you'll meet again and again:

1. **One daemon per user.** Not per session (Signal allows one linked device; an IMAP sync should run
   once per account, not once per session) and not per machine (the data is one person's). All agent
   sessions and the page talk to this one process.
2. **A connection is not a session.** No tokens and nothing minted. The protocol is stateless, so a
   connection carries no conversation and no identity: what the status card reports is `connections`,
   the number that are open.
3. **Per-user by the kernel.** `$XDG_RUNTIME_DIR` is `0700` and ours, so the socket inside it can only
   be reached by this uid. There is no auth of our own, no network route in, nothing to DNS-rebind.

---

## 3. MCP in one short paragraph

MCP here is **newline-delimited JSON-RPC over a Unix socket**. Each message is one JSON object ending
in `\n`. Requests carry an `id`, replies echo it; messages without an `id` are notifications and get
no answer.

There are two protocols and the daemon is built for one of them, so there are two surfaces. Section 6a
explains why. The default build serves `initialize` (version negotiation and handshake), `ping`,
`tools/list`, `tools/call`, and the resource family `resources/list`, `resources/read`,
`resources/subscribe`, `resources/unsubscribe`. The `--modern` build serves `server/discover` in place
of the handshake, `subscriptions/listen` in place of `resources/subscribe`, and the notification
`notifications/cancelled` to end one. That's the whole surface - nothing else is advertised, so nothing
else is answered.

Because the framing is just "lines of JSON", and because both the agent side and the socket side use
the same framing, `mcpcat` has nothing to translate. That's the entire trick of the whole project:
**no HTTP anywhere in the Rust, and no per-session server.**

---

## 4. How the daemon starts

Two doors, two ways in, both must work.

**systemd's way (what production uses).** The `.socket` units own the listening sockets. A connection
arriving wakes the `.service`, which starts the daemon with the already-open sockets handed over as
file descriptors. So the daemon *never* starts before someone needs it, and may exit when idle without
anything being lost - the sockets outlive the process. "The first connection starts it" is literal.

**By hand (what the tests use).** With no `LISTEN_PID`/`LISTEN_FDS`, the daemon binds the socket paths
itself in `$XDG_RUNTIME_DIR`. Both paths have to keep working, or `mcpcat`'s error hints would lie -
so the tests exercise the by-hand path and the systemd units exercise the handed-over one.

One subtlety in the systemd handover: the daemon gets **one socket per door** and must tell them apart.
The order systemd passes file descriptors in is nobody's to assume, so each unit names its own
(`FileDescriptorName=readonly`, `...=admin`, and `main` for a bare door) and the daemon reads
`LISTEN_FDNAMES`. The match has to be exact in both directions - a name the daemon does not declare, or
a declared door nothing was passed for, and it **refuses to start** with exit 2 rather than run with a
door that silently serves nothing. Note that `FileDescriptorName=` must be set explicitly: left out,
systemd names the descriptor after the unit file, `.socket` suffix and all.

---

## 5. Doors: several MCPs, one daemon

A backend declares one or more **doors**. A door is a socket suffix plus the tools served on it, and
each one is its own MCP - `mcpcat` dials it by name and an agent registers against the one it should
have. The demo declares two:

| socket | serves |
|---|---|
| `mcp-demo.sock` | the everyday tools, the resources, the template and the prompt |
| `mcp-demo-admin.sock` | the knobs a person turns, and what the Cockpit page opens |

The first is a **bare** door: its suffix is null, so the socket carries no suffix either. A backend need
not have one at all - a backend whose every door is named makes `mcpcat demo` reach nothing, and you
name the door you want.

A real backend wants more, and the split that earns the design is by what a tool does to the world. Put
everything that can reach a network behind its own door and *offline reads are never gated on the
network* stops being a rule someone has to remember: an agent on the other door **cannot** touch a
network path, because nothing that does is served to it.

Which door a connection arrived at decides what it may do. Four payoffs:

1. **It's a property of the socket, not a claim in a message.** No handshake of our own layered on top
   of MCP, nothing to forge, nothing to trust.
2. **The paths can carry different permissions** (separate systemd units with their own `SocketMode=`).
3. **`mcpcat` needs no flag.** `mcpcat demo-admin` is the whole mechanism.
4. **A short tool list is a better tool list.** An agent offered four tools it can actually use beats
   one offered twenty it has to choose between.

Two things keep the design honest.

**Doors do not nest, and none is a superset of another.** An agent that needs to read something *and*
change it registers both doors. An earlier shape had one admin socket that served everything; this one
does not, because "which of these twenty tools may I call" is a worse question than "which MCP am I
talking to".

**A door is not a boundary.** Everything on the machine is the same user, so never design as though a
door contains anything or protects the user from themself. What a door does is shape what an agent is
*offered* - which is about a sharp tool list, not defence.

The best illustration is `readonly` versus `live`. Reading the local mirror can never fail because
Signal is down; sending can. Putting them behind separate doors makes *offline reads are never gated on
the network* structural rather than remembered: an agent on `readonly` **cannot** invoke a network
path, because no tool that touches one is served there.

**The lib has no idea what "admin" means.** `Door` is a suffix and two slices; nothing in `mcps/libs`
mentions administration. That a door named `admin` is where a person configures a backend is a
convention, held by the backends that name one and by `ui/libs/transport.ts`, which opens it. Nowhere
else.

---

## 6. The spine: `mcps/libs` (the `mcp` crate)

The contract for the whole crate, in one sentence: **a backend implements `Mcp`, declares its `Door`s,
and calls `run`; everything else lives here.** If writing a backend ever needs more than a `Tool`
literal and a function, the crate is wrong and the crate gets fixed - that's the rule.

### The trait (`lib.rs`)

```rust
const EVERYDAY: &[Tool] = &[/* write, read_all, latest, slowly, fails */];
const SETTINGS: &[Tool] = &[/* clear */];

const DOORS: &[Door] = &[
    Door::new(None, EVERYDAY)                    // mcp-demo.sock
        .reading(RESOURCES)
        .matching(TEMPLATES)
        .asking(PROMPTS),
    Door::new(Some("admin"), SETTINGS)           // mcp-demo-admin.sock
        .reading(RESOURCES)
        .matching(TEMPLATES),
];

impl Mcp for Demo {
    const NAME: &'static str = "demo";           // also the socket + unit names
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    fn doors() -> &'static [Door] { DOORS }
    // optional: status(), instructions()
}
```

`name` decides more than the daemon: it becomes the stem of every socket and unit name. A `Door` is a
suffix and what it serves - one constructor taking an `Option`, because a bare door is *the suffix set
to null*, not a second kind of thing, and one builder for each kind of thing it may add. `status()`
defaults to `{}` and must stay cheap (it's read on every page refresh); `instructions()` is optional
guidance handed to the model with the server's identity.

The slices are flat on purpose. An earlier draft made them slices-of-slices so one door could compose
another's tools, but with each door its own MCP nothing composes, so that machinery was paying for a
case that doesn't exist. If a door ever needs two groups, the type gains one layer and the call sites
gain one pair of brackets - not before.

### A tool

```rust
Tool::new("write", "Add a note to the notebook.",
    || json!({ "type": "object", "properties": { "text": ... }, "required": ["text"] }),
    write,
)
.titled("Write a note")
.doing(Hints::WRITES)
```

A `Tool` is a name, a description, a **JSON Schema** for its arguments (`fn() -> Value`), and the
function that implements it. `Tool::new(...).titled("A Nicer Name")` adds a label for a person, in the
manner of `Door::new(...).reading(...)`; `Resource` takes the same. A tool without one omits the field
rather than sending null, and a label never renames anything - `name` is still what a caller says. There is no flag on it saying who may call it: that is settled by which
`Door` lists it. The schema earns its keep twice: it's what the agent sees in `tools/list`, and it's
what the Cockpit page turns into a configuration form - so adding a config field means editing a schema
in Rust, never HTML.

`.doing(Hints::...)` says what the tool does to the world, so a client can decide whether to ask a person
first. It is a hint and never a boundary - a client is told to treat it as untrusted - so keep sorting
tools by door as well. `.returning(schema)` declares the shape of structured output, and a tool that
declares one must answer with data that fits.

The call function gets a `Ctx` holding the already-parsed arguments, borrowed rather than cloned. Its
signature is `fn(&Ctx) -> Result<Out, String>` - an answer for the model, or an error *for the model to
read*. Most tools need only `Ok("done".into())`. `Out::Data` fills `structuredContent`, and
`Out::Link` points at a resource instead of inlining it, which is the wire form of the rule that a large
blob travels by path.

`Ctx` also carries what a call may do while it runs: `ctx.progress(...)` says how far along it is,
`ctx.log(...)` says something to the agent that called, and `ctx.cancelled()` says the caller has given
up. All three cost nothing when nobody asked. `Ctx` deliberately does **not** say which door the call
came through: a tool that would answer differently on two doors is two tools, declared on the door each
belongs to.

### The other things a door serves

A `Resource` is a fixed uri and a read function. A `Template` is a uri *shape* - `mcp://note/{id}` -
whose variables arrive in `ctx.args`, so a template read is written exactly like a tool. A `Prompt` is a
message template **a person** picks, where a tool is what the model calls; its arguments arrive the same
way. Templates and prompts may each offer `.suggesting(...)`, which is what fills in an argument somebody
is part way through typing.

### The two most important rules of the dispatcher

**A failing tool is a result, not an error.** An `Err` comes back as
`{"content":[{"type":"text","text":...}], "isError":true}` - a *result*, never a JSON-RPC error. The
model is meant to read what went wrong and try something else; a transport-level failure would hide
that from it. And a **panicking** tool is treated the same way: the call runs inside `catch_unwind`,
so a panic becomes a failed call ("see the journal for the backtrace"), never a dead connection. This
is why `panic = "abort"` is deliberately *not* set in `Cargo.toml` - with a per-user daemon shared by
every session and the page, one bad request must not take the whole process down. (The panic hook
still prints to the journal - the failure isn't hidden, it's confined.)

**A door is its tool list, so there is no filtering step.** `tools/list` is the door's own tools;
`tools/call` searches the door's own tools. There is no predicate anywhere asking whether this
connection is allowed to see a thing - the question was answered when the backend declared the door,
and the earlier `admin: bool` design's four separate filter sites are simply gone.

A call to a tool served on some *other* door is answered exactly like a call to a nonexistent one
(`no such tool: X`). Not for secrecy - doors aren't a boundary - but because that's the truth from that
connection's point of view, and a hint about a tool it can't call helps nobody.

Nothing marks tools on the wire, either. The old `_meta: {"mcp-rust/admin": true}` existed so the page
could tell settings from everyday tools on a shared socket; with the admin door serving *only* the
knobs, being listed there is what qualifies a tool, and the page renders a form for each with nothing
to filter.

### Status: the field every backend gets for free

Every backend has a `mcp://status` resource, synthesised by the spine from the backend's `status()`
plus the three fields only the spine can know: `name`, `version`, and `connections` (how many are
open). A backend calls `changed(STATUS)` when something it shows has moved; subscribed
pages re-read it. Nothing polls.

### The sockets and the connections (`sock.rs`)

- **One thread per connection.** A connection's lifetime and isolation are just this socket. It is not
  a session: the protocol is stateless, and nothing about a request is remembered from the last one.
- **Each request runs in its own thread**, so a sleeping tool never blocks its own connection or any
  other. A connection has a single writer thread draining a channel - one `write_all` per message, so
  two answers finishing at once can't interleave, and no lock is ever held across a write.
- **A notification runs on the reader thread**, not its own, and takes no in-flight slot. The only one
  the daemon acts on ends a subscription, which is a change to a list. One consequence is useful: a
  reply to any later request proves the notification was already applied.
- **Two hard caps, both "refuse honestly":** a request may not exceed 1 MiB (otherwise a runaway page
  loop turns `read_line` into an OOM), and at most 64 requests may be in flight (beyond that, answer
  with a BUSY error rather than forking ten thousand threads).
- **Stale socket handling:** before binding, try connecting. If something answers, refuse to start -
  a second daemon would split the state this whole design exists to keep single. If nothing answers,
  remove the stale file and bind.
- **Half-close is a promise:** EOF on read means "finish what you owe, then close", never "abort now."
  On teardown, forget the connection's subscriptions first, then drop the sender - so an in-flight
  request legitimately keeps the writer alive until it answers.

### Subscriptions (`subs.rs`): "someone is watching"

One entry per live connection holding the sender its writer thread drains. On that entry sits a list of
subscriptions, and each one holds the URIs it watches. `changed(uri)` sends a
`notifications/resources/updated` to exactly the subscriptions that asked. No subscribers, no work -
the daemon never runs a timer for a page nobody has open. The registry is a `Vec` because `Vec::new` is
`const` (no lazy init, no dependency) and a per-user daemon has a handful of connections, never
thousands. A poisoned lock is shrugged off (worst case: one stale entry) rather than taken as a reason
to die.

The two protocols open a subscription differently, and this one structure serves both.
`subscriptions/listen` carries a JSON-RPC id, and every notification on it repeats that id so a client
reading one channel can tell its subscriptions apart. `resources/subscribe` has no id, and its URIs
collect on the single entry whose id is `None`, which is why that entry's notifications carry no `_meta`.

Three properties are easy to break and worth stating:

- **The acknowledgment goes out under the same lock that registers the subscription.** It must be the
  first message on that subscription, and a `changed()` on another thread would otherwise overtake it.
  Sending into an unbounded channel never blocks, so holding the lock across it is safe.
- **A subscription holds no thread and no in-flight slot.** `subscriptions/listen` registers, sends the
  acknowledgment and returns; the registry entry outlives the request thread. Park the thread instead
  and two open pages leak two of the 64 slots each.
- **Ending one is something the daemon must see.** A client cancels with `notifications/cancelled`, or
  the connection drops and `forget` clears everything on it. Both are handled, and a test asserts that
  a subscription which ends really does stop the daemon sending.

### 6a. Two protocols, and why the daemon is built for one

MCP `2026-07-28` removed the handshake. Each request names its own version in `_meta`,
`server/discover` reports what a server speaks, and a subscription is a request that stays open.

The daemon builds either way and you install one. The default is the older protocol, because that is
the only build every client here can use: OpenCode 1.18.19 pins `2025-11-25` and the new protocol ships
in SDK packages it does not use. Claude Code implements the new one, but 2.1.238 sends `initialize`
and never probes unless `MCP_PROTOCOL_NEGOTIATION=auto` is set, so `--modern` reaches neither client
unaided. `cargo xtask verify` re-checks that against the clients you actually have.
`cargo xtask install --modern` builds the other, and either way it prints which one it built and who
can use it.

Two files, never both compiled: `rpc.rs` is the new protocol and `rpc_legacy.rs` the old one, chosen by
the `modern` feature in `lib.rs`. **Neither of them asks which protocol a request is using** - the
build already decided - and **no backend source differs between them**. The test suite proves the
second claim by passing both ways, and `rpc_legacy.rs` records the condition for deleting itself.

---

## 7. The relay: `mcpcat`

```
stdin --> --> socket        (agent -> daemon)
stdout <-- <-- socket        (daemon -> agent)
```

`mcpcat` is two `pump` loops and nothing else. Worth knowing before improving it:

- **It cannot corrupt, reorder, or drop a message**, because it never parses one. And it has no flags -
  which tools a connection may see is decided by *which socket* it reaches.
- **It cannot invent a polite error when the daemon dies mid-call**, and deliberately doesn't try: the
  socket ends, we exit, our stdout closes, and the client fails its pending calls rather than hanging.
  Faking a nicer answer would be lying to the agent.
- **Nothing may ever reach stdout but daemon bytes.** One stray `println!` corrupts the stream.
  Diagnostics go to stderr, which the agent captures and ignores.
- **The exit codes are the `ncat` exit codes**, so that `mcpcat` can replace `ncat -U`: `0` for no
  error, `1` for a connection error, `2` for an incorrect command line. A daemon that closes the
  socket correctly gives `0`, even if the client is still there - that is a correct end of a session,
  not a failure. Only a connection that the far end stops gives `1`. A Unix socket has no RST, so the
  kernel reports this as `ConnectionReset` when a socket closes while data that nobody read is still
  in its queue, which is what a daemon that stops in the middle of a request does.
- **`-U` is accepted** because `ncat` uses it. `mcpcat -U <socket>` and `mcpcat <socket>` do the same
  thing, so a command written for one program operates with the other.
- **It never guesses `/run/user/<uid>`.** Without `XDG_RUNTIME_DIR` you're outside a login session; a
  wrong path would fail as "No such file" and hide the real diagnosis. So it resolves names only
  through `XDG_RUNTIME_DIR`, and prints a useful hint when that's missing, plus pointed advice for the
  two common `connect` failures (nothing listening -> enable the socket unit; refused -> the unit may be
  latched from too many failures, `systemctl --user reset-failed`).
- **Buffering is deliberate.** The chunk is 64 KiB (Linux's default pipe capacity, so a whole reply
  usually moves in one read), and the pump flushes after every chunk - `stdout` is a `LineWriter`, so
  leaving the flush implicit would make latency depend on where newlines fall against a chunk boundary.

### Why this program exists at all

`mcpcat` moves bytes between stdio and a socket, and `ncat -U <socket>` already does that. Three facts
decide the question, and they are written here so that nobody has to find them again.

**The specification permits this transport.** The stdio binding says:

> Standard streams are the canonical channel, but nothing in this binding depends on them except the
> process lifecycle. The wire format (one newline-delimited JSON-RPC message per line over a reliable
> bidirectional byte stream) works unchanged over **Unix domain sockets**, TCP connections, or any
> similar channel.

and the transports page tells a custom transport on a byte stream to use that same format instead of
a new one. Newline-delimited JSON-RPC over a Unix socket is thus the recommended shape, not a trick.

**No client implements it.** stdio and Streamable HTTP are the only *standard* transports. A Unix
socket is a custom transport, which a client can support and no client we use does. `mcpcat` supplies
the missing part. The gap is in the clients, not in the protocol - so **when a client can open a Unix
socket, delete `mcpcat`.**

**The stock tools work, and they are larger.** Both of these give the same result as `mcpcat`:

```sh
S=$XDG_RUNTIME_DIR/mcp-demo.sock
ncat -U "$S"
socat -t60 STDIO "UNIX-CONNECT:$S"
```

Measured for one live session:

| program | PSS | RSS | libraries |
|---|---|---|---|
| `mcpcat` | **0.6 MB** | 2.3 MB | 4 |
| `socat -t60` | 1.3 MB | 4.0 MB | 8 |
| `ncat -U` | 2.9 MB | 7.9 MB | 12 |

PSS is the column to read: RSS counts shared library pages, and `ncat` links twelve of them. `ncat`
costs about five times more for each session, which is the range that the table in AGENTS.md exists
to argue against. The `ncat` figure moves between 2.9 MB and 3.5 MB from run to run; the lower value
is written here. That is the whole reason we keep our own program.

Two warnings if you use the stock tools to examine a daemon. Give `socat` the `-t60` option: without
it, `socat` closes the connection 0.5 seconds after the input ends, and a tool that operates for more
time than that loses its result. Do not use the `ncat --no-shutdown` option: `ncat` then does not
close the write half, the daemon never sees the end of the input, and the command stops and waits.

---

## 8. The backend: `demo`

There is one, and it exists to be **copied**. `mcps/demo/src/main.rs` is one minimal example of every
feature the lib serves, so starting a backend means copying that file and deleting what you do not
need. The state is a notebook - a `Mutex<Vec<String>>` and nothing more - because the point is the
surface, not the storage.

What each part is there to show:

| | shows |
|---|---|
| `write` | the ordinary tool: read the arguments, do the work, answer with a line of text |
| `read_all` | structured output - it declares an `outputSchema` and answers with data that fits |
| `latest` | a `resource_link`, pointing at a resource rather than copying it into the answer |
| `slowly` | the three things a running call can do: report progress, talk to its caller, notice the caller has gone |
| `fails` | a failure reaching the model as a readable result, never as a transport error |
| `clear` | why a door is not a permission level: emptying the notebook is destructive, so a person reaches it and an agent does not |
| `mcp://notes` | a resource a page subscribes to, so the page stays live with nothing polling |
| `mcp://note/{id}` | a template: one uri shape standing for many resources, with completion over the variable |
| `review` | a prompt - picked by a person, where a tool is called by the model - with completion over its argument |

Two implementation subtleties worth carrying to a real backend. The tools drop their lock on the
notebook *before* calling `changed()`, because a subscriber's reader may call straight back in and
holding a lock across a notification risks a deadlock. And `slowly` says nothing on its way out when it
finds it has been cancelled: once a caller has given up, the protocol forbids any further message about
that request, and a parting log record would be one.

---

## 9. systemd units and deployment (`xtask`)

Each backend ships one `.socket` unit **per door** in `deploy/`, each pinning its own
`FileDescriptorName=`, plus one `.service`. The service `Requires` every socket, so whichever door
wakes the daemon it receives the whole set - which matters, because the daemon refuses to start
without all of them. `ExecStart` uses `%h` (an absolute path - systemd never consults `PATH`), and
`EnvironmentFile` is dashed-optional. `RestartPreventExitStatus=2` - exit 2 is a config error that
retrying can't fix and a restart loop would only hide, and it is what the daemon exits with when its
declared doors and the sockets it was handed disagree. There is deliberately no `[Install]` on the
service: the **sockets** are enabled, not it; a backend that must keep running to *receive* (e.g.
Signal) adds `WantedBy=default.target`.

`xtask` is what a Makefile would have been, as a program - because "nobody should have to remember
where things go". `cargo xtask install` builds, places binaries and units, enables the sockets,
restarts anything already running onto the fresh binaries (via `try-restart`, so it never starts
something deliberately stopped), builds the Cockpit pages if `bun` is present, and prints the exact
agent-registration lines. Two correctness details: binaries are replaced by **rename** (writing over a
running one fails `ETXTBSY`; rename is also atomic, so no half-binary), and uninstall **names every
file** - it reads them from `mcps/<name>/deploy/` in *this* workspace, so however many doors a backend
grows, it still cannot touch another daemon that happens to share the `mcp-` prefix, and it never
points a wildcard at `~/.config/systemd/user/`.

---

## 10. The web surface (`ui`)

`ui/` is one Bun source tree built into one Cockpit package per backend - only the *output* is split,
so the shared `libs/` are ordinary imports and one typecheck covers everything.

The one rule: **`libs/transport.ts` is the only file that may mention `cockpit`.** Everything above it
sees a `Wire`: send a JSON-RPC message, get messages back. Replacing Cockpit means rewriting that one
file (plus a small server-side WebSocket relay) and no view changes at all. That's why there's no
`cockpit.spawn` (the daemon does everything, never the page) and no `cockpit.file` (configuration goes
through admin tools). What doesn't port: Cockpit's PAM login - a replacement would have to build a
front door, and it would be worse than the system password against an audited codebase.

Two levels of page:

- The **free page**, requiring no UI code at all: a status card plus one form per admin tool, generated
  from that tool's JSON Schema. One line does it: `page("demo", "Demo")`.
- A **bespoke view**, for what a form can't express - a live list, a message browser, a job log. It's a
  callback that returns a node, so the free part still comes for free (`demo/main.ts`).

The page opens the backend's **admin** socket, by convention, because that is where a backend puts the
knobs a person turns. Doors do not nest, so it is not a superset of anything: the page sees the admin
door's tools and nothing else. It also probes, exactly as Claude Code does - `server/discover` first,
`initialize` if that fails - so one page works against either build.
The status card *watches* `mcp://status` (the daemon pushes; nothing polls), and the Settings section
filters tools by the daemon's own `_meta` marker rather than guessing. The schema->form maps
`enum`->select, integer/number->number, boolean->checkbox, and `format:"password"` keeps a secret out of
the page's own display - it only ever goes in, never comes back.

---

## 11. Trace one request end to end

The agent asks the `write` tool to add a note:

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"write","arguments":{"text":"buy milk"}}}
```

1. The agent writes this to `mcpcat`'s stdin.
2. `mcpcat` connects to `$XDG_RUNTIME_DIR/mcp-demo.sock` (the bare door) and forwards the line
   unchanged.
3. The daemon's accept loop hands the connection to its own thread, which reads the line, parses it,
   and spawns a request thread that calls `rpc::answer::<Demo>(...)` with the `&'static Door` that
   listener belongs to - decided by which socket accepted the connection, and by nothing else.
4. `answer` records the request as running, builds the `Wire` that carries progress and log records
   back, and hands off to `feature::tools_call`, which finds `write`, builds a `Ctx` over
   `{"text":"buy milk"}`, and runs it inside `catch_unwind`.
5. `write` locks the notebook, appends the note, **drops the lock**, then calls `changed(notes)` and
   `changed(status)` - so any subscribed page is told right away.
6. `answer` takes the request off the running list. Had the caller cancelled meanwhile, the reply would
   be dropped here and never written.
7. The reply is wrapped and written through the connection's single writer thread; `mcpcat` forwards it
   to its stdout, where the agent reads it.
8. Because the connection came in on the bare door, `clear` is not in that door's tool list at all:
   `tools/list` would never have shown it, and a call would have answered `no such tool: clear`.

---

## 12. What the tests prove

The test suites all follow the same discipline: **assert the requirement, and drive the path
production takes** - a spawned binary, a real socket, real newline-delimited JSON-RPC. (This is the
response to the sibling repo's tests that stayed green while the daemon couldn't start.)

**Every suite runs twice**, once per build:

```sh
cargo test --workspace
cargo test --workspace --features modern
```

Passing both ways is the evidence for the claim that a backend's source is the same whichever protocol
carries it. No test names a protocol version; `mcps/libs/src/testing.rs` hides that behind `open()`,
`watch()` and `wants_logs()`.

**What `cargo test` cannot tell you is what a real client makes of the bytes.** The suite drives the
daemon with a client of ours, and both of the faults that reached a working build got past it: a
caching field the specification requires, and a Claude Code release that stopped probing. `cargo xtask
verify` closes the cheap half - it installs each build in turn and asks Claude Code and OpenCode about
every door, using only the checks that need no model.

- `mcps/libs/src/feature.rs` - the parts where a mistake is silent: a template variable matches one run
  of characters and never crosses a `/`, so one shape cannot capture another's namespace; a long list
  pages through every item exactly once and the last page offers no cursor; a cursor we did not issue is
  refused rather than restarting, which would loop a paging client forever; structured output is also
  sent as text; a link carries no payload. Alongside it `sock.rs` tests the fd handover as a pure
  function: names map to doors whatever order they arrive in, a door nothing was passed for refuses, and
  a name the daemon does not declare refuses too.
- `mcps/demo/tests/daemon.rs` - every feature, through a real socket: the notebook is shared by every
  connection; a tool answers with structured data it promised the shape of, or with a link instead of
  the thing itself; a failing tool answers the model rather than breaking the call; the everyday door
  cannot `clear` and the admin door can; a template serves one resource out of many and suggests while
  you type, as does a prompt; a prompt refuses to build without the argument it requires; a long call
  reports progress and talks to its caller **only when asked**; a cancelled call is never spoken of
  again; **a client that has finished asking still gets its answer**; a page hears about a change until
  it stops watching; `mcp://status` counts the connections that are really open. Plus the perf
  regression guard: a `tools/call` round trip stays under a millisecond.
- `xtask/src/main.rs` - the parsers `cargo xtask verify` reads client output with, against output
  captured from the real programs: a door is never confused with one whose name starts the same
  (`demo` against `demo-admin`), colour is stripped without eating the words, and an expectation is met
  only by the right answer - a refusal counts only if it names the version we do speak.
- `mcpcat/tests/pipe.rs` - drives the real `mcpcat` binary against a fake daemon (a `UnixListener` in the
  test process - its whole job is moving bytes, so anything on the other end will do): bytes go both
  ways unchanged; nothing of ours is ever added to the stream; a daemon that closes correctly is a
  clean exit while one that stops with a request unread exits 1; the agent letting go is a clean exit
  and the daemon sees EOF; a missing socket explains itself; a usage error exits 2 so a unit can tell
  it from a crash; and `-U <path>` parses the same as a bare path, which is what makes the claim that
  `mcpcat` replaces `ncat -U` literally true.

---

## 13. Quirks that look like bugs (and are not)

- **A one-shot `echo ... | mcpcat x` can see `"connections": 0` in its own status read.** The pipe closes
  the connection as soon as the input ends; by the time the daemon computed the count, that connection
  had already gone. The count is correct. Hold the connection open (e.g. `{ printf ...; sleep 2; } |
  socat - ...`) to see the real number.
- **A request outlives its connection.** Disconnect mid-call and the tool still runs to completion; its
  reply lands on a channel nobody reads. Harmless for a cheap tool; for a mail sync it means real work
  continues after the requester left - the reason `notifications/cancelled` support should land with
  the first long-running tool, not later.
- **The service "may exit when idle".** That's the intended operational model of socket activation, not
  today's code behaviour: the daemon currently runs until stopped. Treat it as forward-looking - the
  sockets outlive the process either way.
- **The daemon can be told apart from a crash by an exit code of 2.** `2` is a usage/config error
  (usage, missing `XDG_RUNTIME_DIR`) that a restart loop would only hide; `RestartPreventExitStatus=2`
  encodes that.

---

## 14. The rules, and why each exists

Most rules in `AGENTS.md` are one-line distillations of an incident in the sibling repo. In short:

- **Liveness is a protocol round trip, not "the process is running"** - a proxy there stayed green for
  hours with dead children.
- **A truncated file passes an existence check** - validate content, refuse to act on a stub.
- **Tests assert the requirement, not the implementation** - a test named after the code protects the
  bug as faithfully as it protects the feature.
- **The UI never reads a backend's SQLite** - the backend owns its schema; two readers with private
  assumptions about WAL and half-written rows is a whole bug family.
- **Never a wildcard in `~/.config/systemd/user/`** - other daemons share the `mcp-` prefix; a wildcard
  makes systemd forget eleven live units.
- **Secrets are write-only and never in the tree** - even full socket access can't exfiltrate one.
- **Large blobs go by path, not base64** - same uid, same machine; that's what the boundary is for.
- **Offline reads are never gated on the network** - only sending and fetching-new may fail when the
  far end is down; test with the far end *hung*, not merely stopped.

And the two meta-rules that govern the code itself: **threads, not async** (transport cost is four
orders of magnitude below real work, so it was never a performance decision), and **elegant
simplicity** - the change worth making is one that makes the code shorter *and* the reasoning easier
to state.

---

## 15. File map

| path | what it is |
|---|---|
| `mcpcat/src/main.rs` | the pure-pipe relay agent <-> socket |
| `mcps/libs/` (crate `mcp`) | the spine: trait, features, dispatchers, sockets, subscriptions, testing |
| `mcps/libs/src/lib.rs` | `Mcp`, `Door`, `Tool`, `Resource`, `Template`, `Prompt`, `Ctx`, `Out`, `run` |
| `mcps/libs/src/feature.rs` | every MCP feature, written once and shared by both dispatchers |
| `mcps/libs/src/rpc.rs` | the envelope for MCP 2026-07-28 (`--modern` builds) |
| `mcps/libs/src/rpc_legacy.rs` | the envelope for the `initialize` era, and when to delete it |
| `mcps/libs/src/sock.rs` | doors, socket activation handover, one thread per connection |
| `mcps/libs/src/subs.rs` | who is connected, who is watching what, what is still running |
| `mcps/libs/src/testing.rs` | `Daemon`/`Conn` - drive a real binary over a real socket, in either protocol |
| `mcps/demo/` | one minimal example of every feature; the file to copy |
| `xtask/src/main.rs` | install / uninstall / status |
| `ui/` | one Bun tree -> one Cockpit package per backend |
| `ui/libs/transport.ts` | the only file that knows Cockpit exists |
| `mcps/<name>/deploy/` | one `.socket` per door + one `.service` + `env.example` |
