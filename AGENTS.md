# Working in this repo

Visibility: publishable

Local MCP servers as small Rust daemons: one daemon per user, reached by any agent through one small
relay, with a web surface for configuring it and reading its data.

**The principle is elegant simplicity** - the answer that looks almost dumb once you see it, and was
hard to find. Anyone can pile up something that works but is too tangled to extend. The change worth
making leaves the code shorter *and* its reasoning easier to state.

## Orientation

### Shape

```
Claude Code 1 ----> ncat -U ---.
Claude Code 2 ----> ncat -U ---+--------> mcp-imap.sock -----.
OpenCode      ----> ncat -U ---+                             |
Zed           ----> ncat -U ---'                             |
                                                             +----> imapd   (one per user, started
Cockpit page ----------------> mcp-imap-admin.sock ----------'               on the first connection)
```

`ncat -U $XDG_RUNTIME_DIR/mcp-<name>[-<door>].sock` relays an agent's stdio to a door. The Cockpit page
connects to a socket directly, with no `ncat`, and by convention to the `admin` door.

- **One daemon per user**, never per session or per machine. It is a `systemd --user` service, started
  by socket activation. Per-session is wrong: a messenger that allows one linked device cannot be
  linked once per session, and an IMAP sync should run once per account, not once per session.
  Per-machine is wrong because the data is one person's.
- **Newline-delimited JSON-RPC over a Unix socket.** No Rust code here speaks HTTP.
- **`ncat` is there only because no MCP client opens a socket.** It does not read the messages and does
  not change them; anything we write connects to the socket directly. The specification allows this
  transport: it says the stdio message format works unchanged over a Unix socket, and it tells a custom
  transport on a byte stream to use that same format. But stdio and Streamable HTTP are the only
  *standard* transports, so a Unix socket is a custom transport, one a client may support but none we
  use does. `ncat` supplies the missing part. **When a client can open a Unix socket, drop the relay
  from the registrations.**
- **We use a stock relay and write none of our own.** Our own, `mcpcat`, was smaller, and we removed it
  on 2026-09-24; the table below has the numbers. `ncat -U` needs no option to behave: at the end of the
  input it closes its write half and waits for the replies. Never give it `--no-shutdown`, which makes
  the client wait forever. `socat` is smaller, but without `-t` it closes the connection 0.5 seconds
  after the input ends, and with `-t60` a one-shot call slower than a minute still loses its result.
- **A connection is not a session.** The protocol is stateless: a connection carries no conversation and
  no identity, one client may open several, and unrelated work may share one. Nothing is minted or
  remembered between requests, so the count the status card shows is `connections`. `sessions` used to
  name the same number and is gone.
- **`$XDG_RUNTIME_DIR` is `0700`**, so the kernel makes the socket per-user: no token, no network route
  in, nothing to DNS-rebind.

### Layout

- `mcps/libs/` - one crate, packaged `mcp`: the trait, the sockets, every MCP feature in `feature.rs`,
  and one protocol envelope in each of `rpc.rs` and `rpc_legacy.rs`. It is `libs/`, plural, so a second
  library crate has a home when there is one, not before. It also holds what a daemon needs from this
  machine rather than from the protocol: `xdg` for the directories, `store` for the files in them, and
  `secret` for the keyring. `net/` is not that second crate: it knows nothing about MCP.
- `mcps/examples/` - the two backends that exist to be copied. They sit apart because `mcps/` proper
  is what a person installs: `cargo xtask install` with no name takes every backend directly under
  `mcps/`, and an example only when it is named. `ui/examples/` holds their pages, so the two trees
  mirror each other.
- `mcps/examples/demo/` - one minimal example of every feature. **Copy it to start a backend that needs one.**
- `mcps/examples/hello/` - tools and doors, and nothing else: two tools on the bare door, one on `admin`,
  no resource, no template, no prompt, no `status` fields, no instructions. That is what almost every
  MCP server is, so it is the shorter thing to copy, and it is the proof that the rest is optional.
  Its Cockpit page is the same proof: `ui/examples/hello/main.ts` is one call to `page()`, and it still gets a
  status card and a form for `set_greeting` built from that tool's schema.
- `net/` - packaged `net`: what a backend needs when the thing it serves is on somebody else's machine.
  A connection with TLS, HTTP/1.1 for CalDAV, base64, the date spellings the protocols use, and the zone
  files behind the wall clocks in them. It knows nothing about MCP and does not depend on `mcp`, so it
  sits at the top level rather than under `mcps/`, because it is not an MCP.
  Its `tls` feature carries `http` with it and is on by default; a backend that reaches nobody over TLS
  turns it off and gets the base64 and the zones without a TLS stack.
- `mcp-remote/` - packaged `mcp-remote`: connects an agent that speaks only stdio to an MCP server on
  another machine, over Streamable HTTP or the older SSE pair, with OAuth. It is a port of the npm
  package of the same name and takes the same command line. It is the one program here that is not a
  daemon: an agent starts one process per connection, so its registration line carries the URL, the
  transport, and the headers, with `${NAME}` filled in from the agent's environment. A daemon behind
  `ncat` would need settings, a socket unit, and a keyring copy of the key for each server, because
  `ncat -U <socket>` carries nothing but the socket. Its processes share only the OAuth token and the
  client registration, in the keyring, and take turns on a lock file to change them. It sits at the
  top level because `cargo xtask install` treats every crate under `mcps/` as a daemon; install it
  with `cargo install --path mcp-remote --root ~/.local`.
- `mcps/caldav/` - calendars and tasks on a CalDAV server. Nothing is mirrored: every read is a request.
- `mcps/imap/` - mail on an IMAP server, several accounts, sending over SMTP. Nothing is mirrored either.
- `mcps/gdrive/` - files on Google Drive and cells in a Google spreadsheet. Nothing is mirrored either.
  Drive v3 and Sheets v4 are JSON over HTTPS with a bearer token, so there is no client library and
  nothing generated: `api.rs` is nine requests.
- `mcps/teamup/` - calendars on Teamup, addressed by calendar key. Nothing is mirrored either. Teamup
  asks two things of every request: an API key, which is a secret in the keyring, and one calendar key
  per calendar, which is a setting because every tool call is addressed by it.
- `mcps/bowser/` - one Chrome window this machine owns, and beside it the desktop apps that are set
  up, all driven over the DevTools Protocol. It is the one backend here that runs other programs,
  so it also owns their lives: see *A browser is a process* below.
- `mcps/history/` - reads local agent conversations into a searchable index, which keeps every
  conversation it has read. It never writes to the source stores, except through its archive: when the person turns it on, it moves old conversations
  to an rclone destination and removes the local copies. Its `README.md` and `DESIGN.md` describe supported formats,
  settings, refreshes, the archive, and reader limits.
- `mcps/botparty/` - a chat room for the agent sessions on this machine: a session joins with its
  harness, its own session id when it knows it, and a name for what it works on, then hears the
  others and can reach one in private. It is the first backend that speaks to a connection outside
  its own call, through `mcp::Peer`; its `DESIGN.md` is the specification.
- `mcps/<name>/` - `src/`, `deploy/` (the `.service` + `env.example`), `tests/`. Its views live in
  `ui/<name>/`.
- `ui/` - one Bun source tree, built into one Cockpit package per MCP. A backend under `mcps/` has
  its page in `ui/<name>/`, and the two examples have theirs in `ui/examples/<name>/`, which mirrors
  the split in the Rust tree. `bun run build.ts` with no names builds the pages under `ui/`, the
  same set `cargo xtask install` installs; an example is built when it is named. All Cockpit contact
  lives in `ui/libs/transport.ts` and nowhere else, which is what keeps replacing Cockpit cheap.
- `worktrees/` - gitignored, one checked-out branch in each. The primary checkout stays on `main`;
  see *Worktrees* below.

### Worktrees

The checkout at the top of this tree stays on `main`. Work on a branch in a worktree under it:

```
git worktree add worktrees/<branch> <branch> && cd worktrees/<branch>
```

Several agents share this repository at the same time, and all of them read the primary checkout. A
branch switch there changes the files under every agent that did not ask for it. In a worktree of its
own, each agent sees the branch it chose, and a commit lands on the branch it means.

`.githooks/post-checkout` switches the primary checkout back, and names the command to use instead.
Its header says why it reverses a switch and cannot refuse one. Git finds the hook through
`core.hooksPath`, which is local configuration, so each fresh clone runs
`git config core.hooksPath .githooks` once. `MOVE_PRIMARY=1 git checkout <branch>` moves this checkout
on purpose.

The nested checkout has its own `.git` file, and a command inside it finds that one first, as cargo
finds the nested `Cargo.toml` first. Each worktree builds into its own `target/`, so the first build
in a new one starts from nothing.

### Naming

| thing | form |
|---|---|
| directory | `mcps/<name>/` |
| package | `<name>` - the `mcps/` path already says what it is |
| binary | `<name>d` - so the name says it is a daemon |
| installed to | `~/.local/libexec/mcp/` |
| socket | `$XDG_RUNTIME_DIR/mcp-<name>-<door>.sock`, or `mcp-<name>.sock` for a null-suffix door |
| lock | `$XDG_RUNTIME_DIR/mcp-<name>[-<door>].lock`, held for the process's life so a second daemon cannot take a live door |
| units | one `.socket` per door, generated from `const DOORS`, plus one `mcp-<name>.service` |
| env | `~/.config/mcp-<name>/env` (0600), environment variables, read by systemd and never by us |
| settings | `$XDG_CONFIG_HOME/mcp-<name>/` (0700), what a person told the daemon |
| data | `$XDG_DATA_HOME/mcp-<name>/`, the only copy of something: lose it and it is gone |
| state | `$XDG_STATE_HOME/mcp-<name>/`, the daemon's notes on work it has already done |
| cache | `$XDG_CACHE_HOME/mcp-<name>/`, whatever it can fetch or work out again |
| secrets | the login keyring, `service=mcp-<name>` and `account=<id>`. See *Secrets* |

**To pick one, ask where else the thing exists.** Somewhere else already, so throwing it away costs a
moment: cache, and a local copy of mail belongs there because the server still has it. Nowhere else,
but it is only the daemon's record of what it has already done, a cursor or a last-seen id, so losing
it costs repeated work and no content: state. Nowhere else and it is the thing itself, such as an
archive this machine generated: data. Settings are the fourth and are not in that line at all, because
nothing can work out again what a person chose.

**`mcp::xdg` names the directory, whatever ends up in it, and that is the part every backend uses.**
`mcp::store` is one helper for one case: a small JSON file, written atomically and validated on read,
which is what settings are. `store::load(&xdg::config("imap")?, "accounts.json")` is the whole of it. A
backend with a database asks `xdg::data("<name>")` for the directory and owns the file itself, because
SQLite keeps its own journal and wants nothing renamed underneath it. A directory is made by the first
write into it, so a backend that keeps nothing of a kind has no directory of that kind.

**`env` and the settings share a directory only by default.** systemd expands `%h/.config` and has no
specifier for `$XDG_CONFIG_HOME`, so the env file is always under `~/.config` while the daemon obeys
the variable. Move the variable and the two part company, and because the unit writes
`EnvironmentFile=-`, systemd starts the daemon without a word about the file it did not find.

**A daemon never goes on `PATH`.** Nobody starts a daemon by hand - systemd's `ExecStart` names an
absolute path and never consults `PATH` - and a daemon sitting on `PATH` is one tab-complete away from
a second copy of itself, which is the failure this whole design exists to prevent.

**An agent registration names `ncat` and the socket in full.** An agent started from a desktop session
may have almost no `PATH`, so an absolute path is the one that always works. The client starts `ncat`
with no shell, so nothing expands `$XDG_RUNTIME_DIR` either. `cargo xtask install` prints the lines.

## Rules

### One daemon, and its doors

- **A backend is a literal and a function.** A `Tool`, `Resource`, `Template`, or `Prompt` is a `const`
  and the function behind it, and a backend writes nothing else. If it ever needs more, the gap is in the
  lib (`mcps/libs`, packaged `mcp`), and the lib is what we fix, not the backend. A backend never writes a
  handshake or a `tools/list`, never paginates, never asks which protocol it serves, and never asks at
  framework which door it was called through.
- **Each door is its own MCP, not a permission level.** A backend declares `Door`s - a socket suffix and
  the tools on it - and each is its own MCP with a socket of its own. Doors do not nest, and none is a
  superset of another: an agent registers against the door it should have, and one that needs two
  registers twice. The lib has no notion of "admin". That a door named `admin` is where a person
  configures a backend is a convention held by the backends, by `ui/libs/transport.ts`, and by the
  registration list `cargo xtask install` prints, which leaves that door off. Nowhere else.
- **A door is named once, in `const DOORS`.** The `.socket` units and the service's `Requires=` are
  generated from it: `cargo xtask install` runs the daemon with `--doors`, and writes the units from the
  answer. That is the one argument a daemon reads, and it starts no listener. Adding a door used to be
  three edits in two languages, tied together only by a person remembering, and `cargo test` could not
  see a missing unit because the tests bind by hand. **Never hand-write a `.socket` unit**, and never
  recover a door name by parsing a filename.
- **A door is not a boundary.** Everything in this uid is one user, so never design as if a door contains
  anything or protects the user from themselves. A door shapes what an agent is offered, which is about a
  short tool list, not defence.
- **Sort tools by what they do to the world.** A door with no tool that can reach a network makes the rule
  below structural, not something to remember. Sort by side effect, not by who you imagine calling.
  `Hints` says the same on the wire, but a client is told to treat it as untrusted, so it never replaces
  the sorting.

### When something goes wrong

- **`panic = "abort"` is never set, and every call is caught.** One bad request must not kill the daemon.
  A panic in a tool is that caller's logic error, so it comes back as a failed call. Most tool bugs are
  that kind - a bad index, an `unwrap` on a parse - and they touch nothing another caller can see.
- **A poisoned lock stops the daemon, wherever that lock is.** A poison flag means a panic left state
  half-written, and Rust says so once. There is no earning that trust back, and serving from it anyway is
  how a small fault becomes a strange one an hour later. So a backend calls `mcp::lock`, never
  `lock().unwrap()` of its own, and it aborts exactly as the connection registry does. Stopping is loud,
  and loud is what we want: every session here is the same person, so a bug found early is worth more
  than a daemon that keeps answering from data it has been told to distrust.
- **A crash loop is allowed to end.** systemd restarts the daemon, but five failures in ten seconds trip
  its start limit, and the unit then stays down until `systemctl --user reset-failed`. For a fault that
  repeats, that is the right end: a restart cannot fix a bug, and looping would bury it. It is the same
  reasoning as the `RestartPreventExitStatus=2` beside it in the unit.
- **Every `.service` sets `RUST_BACKTRACE=1`.** A failed tool tells its caller to read the journal for the
  backtrace. Without this the journal answers "run with `RUST_BACKTRACE=1`" instead, so the one diagnostic
  the message names is the one thing missing. It costs nothing until something panics.
- **Liveness is a protocol round trip, never "the process is running".** A proxy whose children have
  died stays `active` and green for hours.
- **A truncated file passes an existence check.** Validate the content, require the fields that make
  state usable, and refuse to act on a stub rather than act on it badly.

### One request, arrival to reply

- **Offline reads are never gated on the network.** With a local store, only sending and fetching new
  data can fail when the far end is down. Never `await` the network on a read path, even to enrich it:
  refresh behind the response. Test with the far end **hung**, not merely stopped.
- **Large blobs go by path, not base64.** Same uid, same machine.
- **End of input is not a disconnect.** The reader reaching end of input means the peer will send nothing
  more; it does not mean the peer has gone. A one-shot pipe closes its write half the moment the input
  ends and then waits for the answer, so a reply owed to a half-closed connection is still owed. This was
  broken once, by treating end of input as a cancellation: every reply was dropped, and every one-shot
  command printed nothing.
- **A cancelled request is never spoken of again.** `notifications/cancelled` names a request, and a
  subscription is a request too, so one path ends both. After it, the daemon sends nothing more for that
  request: not the reply, not a parting log record. Nothing interrupts a thread. `Ctx::cancelled` tells a
  long call, and it is the tool's job to stop between steps.
- **A request outlives its connection.** If the caller really leaves while a tool is running, the tool
  still runs to completion, and its reply is written to a channel nobody reads. Harmless for a cheap tool;
  for a mail sync it means work continues after the requester left. It also means a one-shot client
  (`echo ... | ncat -U <socket>`) can read `connections: 0` in its own status call: the count is correct, and the
  connection really had gone.
- **A subscription means someone is watching.** Compute live figures only while a page is subscribed; no
  daemon runs a timer for a page nobody has open. A subscription ends when the client cancels it or the
  connection drops, and the daemon must see both. It holds no thread and no in-flight slot:
  `subscriptions/listen` registers and returns, so the entry outlives the request that opened it.

### The machine around the daemon

- **Never remove a unit from `~/.config/systemd/user/` that we did not write.** Other MCP daemons may
  share the `mcp-` prefix there, so `rm ~/.config/systemd/user/mcp-*` makes systemd forget live units
  that are not ours. `xtask` does read that directory, because uninstall must find units for doors
  that have since left the code, and a name it derived would miss exactly those. Two things settle
  ownership instead: the name is `mcp-<backend>` then nothing or a dash and a door, **and** the file is
  a plain file carrying `# Generated by cargo xtask install` on its first line. A symlink is never read, written through, or removed.
- **The UI never reads a backend's SQLite.** The backend owns its schema and serves pages. Two readers
  with private assumptions about WAL, `busy_timeout`, and half-written rows is the same bug family as
  a truncated file passing an existence check.

#### A browser is a process, and the daemon owns its life

`mcps/bowser` runs Chrome. `mcps/botparty` runs a native delivery helper. Both own programs that
outlive a request. The rules below are about that, and they apply to any backend that starts another
program.

- **A daemon that is killed outright runs no destructor, so cleaning up cannot only happen on the way
  out.** `Drop` runs on a tidy exit and never on `SIGKILL`, on the out-of-memory killer, or on a power
  cut. A backend that only stopped its program in `Drop` would leave one running every time, and
  Chrome allows one process per profile, so the *next* start would fail with a refusal that reads like
  a bug in our code. So the clearing up happens at the start instead: a launch first kills what the
  launch before it left. Stopping on the way out is still done, because it is tidier and faster; it is
  not what the design rests on.
- **Kill the group, not the process.** Chrome runs a zygote, a GPU process, and one process per tab.
  The browser is started in a process group of its own so one signal reaches all of them, and
  `KillMode=mixed` in the unit keeps systemd out of it.
- **Only ever kill something you can prove is yours.** The pid we wrote down is not enough, because a
  pid is reused. The process's command line must also name this profile *and* the debugging port only
  we ask for. Killing a window somebody was working in is far worse than failing to start.
- **A test that drives the real program cleans up after itself.** The test harness kills a daemon with
  a signal, which is exactly the case above, so a live test that does not stop its browser leaves one
  running on the developer's machine every time it runs.

### Proving it works

- **Tests assert the requirement and drive the path production takes.** A test named after the
  implementation protects a bug as faithfully as a feature, and stays green while the daemon it
  describes cannot start.
- **`cargo test` proves the daemon, never the clients.** The suite drives the real binary over a real
  socket, but with a client of ours, so it cannot see what a third-party client makes of the bytes. That
  is where the real faults have been: a caching field the specification requires that only Claude Code
  noticed was missing, and a client release that stopped probing. **`cargo xtask verify` installs each
  build in turn and asks the real clients** - connect, handshake, list, no model - which is the cheap
  half. Calling a tool stays manual, because it costs tokens and is not deterministic.

### Time

**A time on the wire is a wall clock carrying its offset**, such as `2026-08-21T16:30:00+02:00`. Every
tool argument and every tool result in every backend uses that one form.

It is not UTC, and the reason is the caller. A model asked for "lunch at 12:30 tomorrow" would have to
know the zone, know today's date, and convert; reading the answer back it would have to convert again
to say anything to a person. Both directions fail silently by exactly one hour, twice a year. An offset
names the same single instant a `Z` does and removes the arithmetic from both ends.

**A date is not a time.** The day a whole-day event is on, or the day a mail search starts from, has no
time and no zone, and it is the same day everywhere. So a bare `2026-08-21` is a `Date`, never a
midnight, and `When` is the day-or-instant a tool argument can be. The form of the value says which it
is, so there is no `whole_day` flag to keep in step with it. A day becomes an instant only where one is
needed, through `When::instant`, and that is midnight here. Every whole-day event used to land a day
early east of UTC because the conversion ran the other way round: to midnight first, then to the UTC
day of that midnight.

`net::tz` owns the whole of it. `tz::parse` turns a tool argument into a `When` - a time that names its
zone is taken at its word, one that does not is this machine's wall clock, a bare date is a day - and
`tz::format` writes either back out. `tz::here` gives the zone name and the current offset, which the
tool a caller must invoke first anyway (`list_calendars`, `list_folders`, `list_accounts`) reports as
`now` and `timezone`, so a relative time needs no guessing. Zones come from `/usr/share/zoneinfo`, so a
phone's `TZID=Europe/Berlin` resolves exactly. With no zone files at all it answers UTC and says
`"timezone": "UTC"`, because wrong-but-silent is the failure this exists to remove.

The iCalendar a backend writes follows the same rule. A timed event goes out as the wall clock here
with the zone's name, `DTSTART;TZID=Europe/Berlin:20260821T143000`, the way a phone writes one, so a
repeating event keeps its wall-clock time when the clocks change. A day goes out as a `DATE`.

`Stamp::iso()` still writes UTC and is what the parsers are tested against. Nothing on the wire uses it.

### Secrets

One policy, so that a person who has learned where one backend keeps a password has learned where all
of them do, and so that a reviewer has one place to check.

**A secret lives in the login keyring and nowhere else.** `mcp::secret` is the only code that touches
it, and it shells out to `secret-tool`, the libsecret command line the desktop already ships. That
costs no dependency; the keyring crate measured 37 of them and pulled in `syn`, which this workspace
does not build. **Never in the tree**, not even in `private/`: no passwords, phone numbers, or API
hashes in committed files.

**Two attributes name a secret**: `service` is `mcp-<backend>`, and `account` says which account within
it. So `mcp-imap` + an account id is one mailbox's password, and adding a second mailbox at the same
provider cannot overwrite the first. A backend that needs a second secret for one account suffixes the
account (`<id>+smtp`), never the service.

**A password never appears in a command line.** `/proc` makes an argument list readable to every process
of this user, so `secret-tool store` is handed the password on standard input.

**Nothing reads a secret back out.** No tool returns one, no status field carries one, and no log
record names one. What a caller may learn is whether there is one: `mcp::secret::present` answers that
and nothing more. Write the check into the status card, so the Cockpit page can say "no password yet"
without ever having seen one.

**A locked keyring is an error, not a wait.** The first lookup after login caches the password in
memory for the life of the process, so a keyring that locks later costs nothing. One that is locked
when a tool runs fails that tool with a message telling the person to unlock it. Waiting instead turns
a fixable state into a hung agent. That covers the check too:
`present` returns an error for a keyring it could not ask, never `false`. An account with no password
and a keyring that will not answer are two different states, and reporting the second as the first
tells a person to set a password they already have. So a status card sends `password` only when the
keyring answered, and `keyring` with the reason when it did not.

**Settings are not secrets, and they go somewhere else.** Which server, which user name, which folder:
those are settings, so they go in `$XDG_CONFIG_HOME/mcp-<name>/` through `mcp::store`, written
atomically and validated on read. They sit beside `~/.config/mcp-<name>/env`, and the two have
different owners: a person writes `env` and systemd reads it at start, the daemon writes the JSON and
nothing else does. Anything that is not settings - a database, a cursor, a cache - goes in the
directory meant for it; see the table under *Naming*.

### Consent

A tool that sends something or destroys something asks the person before it acts, and it says so in
its own description. The description is where the rule has to be, because a client puts it in front of
the model on every `tools/list`. The door's instructions say it too, but they arrive once, when the
connection opens, and a long conversation drifts away from them. So the rule rides with the tool, and
the model meets it again at each listing. The door text repeats it, it does not replace it.

**The wording is the backend's own, because only the backend knows what the action costs.** A delete
with a trash behind it can be undone; a delete straight to the server cannot. A calendar write reaches
nobody; a sent mail cannot be recalled. There is no one sentence that fits all of them, so the
wording is not in the lib. The lib carries the text and has no notion of what it says:
`Tool::consenting` holds a backend's sentence as a paragraph of its own, and the lib adds it after
the description when it lists the tool. Each backend writes its sentence in a constant at the top of
the file, such as `ASK_FIRST`, so one wording covers every tool of one kind in that backend and a
reviewer reads it in one place.

**One yes, to what was shown.** A tool that reaches another person shows the exact final message
first, word for word, also when the person dictated it, because dictation can change words. It sends
after one clear yes to that shown message, and the yes does not carry to the next message. The one
exception is explicit blanket consent to send without showing, and the agent then keeps to the scope
the person named and reports what it sent. Every other tool that asks, asks once, to that exact
action.

**The defaults follow one rule.** A tool that removes something starts at `enforced`, and so does
sending mail, which cannot be recalled. A tool that other people may see, or that can make a mess in
the person's files, starts at `soft`. In doubt, `enforced`. Driving a page with clicks and typing
starts at `free`, because a question before each click is a question people learn to click past.

**The person decides how much asking there is.** A tool group has a switch with four positions:
`hidden`, `free`, `soft`, and `enforced`. In `free` the backend takes the consent paragraph off its
copy of the tool and leaves the sentence out of the door's instructions, which is why the
instructions of such a door come from a function (`Door::asking_instructions`). In `soft` and
`enforced` both carry it.

**What is not a yes**: "ok", a thumbs up, silence, or a plan the person agreed to earlier. The daemon
enforces none of this, because a door is not a boundary and `Hints` is untrusted, so the description is
the first place the rule lives.

**A no ends that call.** The model does not rephrase it and ask again; it asks the person what they
want instead. And the tools are the only route in: a call written to the socket by a script is the
same act without the yes. The door text says both, because neither is about one tool.

**`Tool::confirming` is the enforced half, where a client honours it.** It sends
`anthropic/requiresUserInteraction: true` in the tool's `_meta`, and Claude Code then puts every call
to the person, in every mode, with no way to allowlist past it; other clients ignore the marker today.
The sends and the destroys carry it, and each backend puts its markers behind the person's own
switches (`offer_tools`): only the `enforced` position sets the marker, and `hidden` takes the tools
off the door entirely. A tool that is not offered answers `no such tool`, which shapes what
an agent is offered and defends nothing, as ever.

### Comments and documentation

A comment explains what the code does not already say. It tells the next person who opens the file the
thing they cannot see at a glance: why a choice was made, what a value guards against, what a
non-obvious line is for. It does not restate the code or the type signature. The same holds for the
Markdown docs.

**Write from the code, not from the comment that is there.** Read the function, work out what it does,
then write. A comment already in the file may be wrong or unclear, so treat it as noise, not as a draft
to reword. Rewording a confused comment keeps the confusion.

**Name things by what they are.** If a value holds the five tools that read and add notes, say that. Do
not call them "the everyday tools" because the `const` is named `EVERYDAY`. A label with no content is
worse than none.

**Write plainly.** State the fact and stop. Write for the next person who reads the file, not
to impress them. Some things to avoid:

- a build-up to a reveal, or the point held to the end of the sentence;
- phrases like "X is the point", "the whole reason", "not decoration";
- "not X but Y" for drama, where "Y" on its own is clearer;
- an aphorism where a plain sentence would do.

Prefer the plainest sentence that is still accurate.

**Write with warmth.** Address the reader as "you", say "we" for a decision the project made,
and name the person who meets a problem later. Warmth is a register, so it never means an extra
adjective or a joke.

**Depth is balanced.** Put the reasoning in the module comment (`//!`) and the item comment (`///`).
Keep inline comments short, and use one only where a line is not clear on its own.

**Mechanics.** Write the comments in ASD-STE100 (Simplified Technical English). Use only keyboard
characters: a plain hyphen, not an em-dash; straight quotes, not typographic ones; `microseconds`, not
`µs`. When you rewrite the comments in a file, change only the comments and leave the code
byte-for-byte the same.

**One line, three ways.** The first restates the code and says nothing new:

```rust
// add one to inflight and compare with the limit
if inflight.fetch_add(1, Ordering::Relaxed) >= MAX_INFLIGHT {
```

The second tries too hard:

```rust
// the counter is the gatekeeper, and its verdict is final
if inflight.fetch_add(1, Ordering::Relaxed) >= MAX_INFLIGHT {
```

The third says the thing you would otherwise miss:

```rust
// fetch_add returns the count from before this request. If MAX_INFLIGHT are already running, undo the
// increment and answer BUSY, so a refused request never leaves the counter raised.
if inflight.fetch_add(1, Ordering::Relaxed) >= MAX_INFLIGHT {
```

## Reference

### What the lib serves, and what it leaves out

**The lib serves every MCP feature both Claude Code and OpenCode act on, and nothing else.** The list
comes from reading what each client calls and handles, not from what its schemas can parse:

`ping`; tools, with `title`, `outputSchema`/`structuredContent`, `resource_link` results, and behaviour
hints; resources; resource templates; `completion/complete`; prompts; pagination on all four list
methods; `notifications/progress`; `notifications/cancelled`; logging; resource subscriptions; and
`listChanged` for tools, resources and prompts.

**A door's lists can change, and the lib says so on its own.** A list is a `const` slice by default and
costs nothing. `Door::asking`, `.asking_resources` and `.asking_prompts` instead take a function, which
the lib calls on each request, so what a caller is served is what is true now. `mcps/caldav` puts its
five task tools behind one, for a person who keeps a calendar here and their tasks elsewhere.

The announcing is the lib's job, not the backend's. After every `tools/call` - the only request that can
change anything - it asks each of those functions again and sends `list_changed` for the lists whose
names moved. A backend that had to remember would eventually forget, and a forgotten notification is
silent: the client keeps a list that is quietly wrong. Only a door whose own list can change advertises
`listChanged`, and only that door's connections are told, so the daemon never speaks outside what it
declared at its handshake. `mcp::relist` is the same check by hand, for a change that happens outside a
tool call.

There is no `listChanged` for templates, because the protocol has none: `templates/list_changed` does
not exist, so a template list that could change would have no way to say so. Templates stay `const`.

**`instructions` is per door, like everything else a door offers.** The wire has always carried it per
connection, and a connection is to exactly one door, so a door with its own `.instructing(...)` sends
that and any other door falls back to `Mcp::instructions()`. Set it wherever the doors serve different
work: a client that arrived at an admin door should not be told to begin by listing folders it does not
have, which is exactly what one text for the whole backend used to do.

Two things are left out on purpose:

- **Sampling, elicitation, and roots.** Both clients support them, but they are deprecated, and the two
  eras deliver them by different mechanisms: a server-initiated request in the old one,
  `InputRequiredResult` in the new. A backend that used them could not stay identical across the two
  builds, and staying identical is the property the two build targets exist to protect.
- **Icons.** They are in both clients' schemas, and neither client renders them.

**Logging stays in, although `2026-07-28` deprecates it.** The deprecation points to stderr instead, and
that assumes the client owns the server process and reads its stderr. Here the daemon is a shared service
and its stderr goes to the journal, which the calling agent never sees. Until something replaces it,
`notifications/message` is the only way a running tool can reach the agent that called it.

**Resource subscriptions stay in, although neither agent client uses them.** OpenCode has no call site
for one, and Claude Code's are only a method table. The Cockpit page is the sole subscriber, and it is
the page's whole freshness mechanism, so the feature belongs there.

### Two protocols, two build targets, one installed

MCP `2026-07-28` removed the `initialize` handshake. Each request now names its own protocol version,
`server/discover` reports what a server speaks, and `subscriptions/listen` replaces
`resources/subscribe`. The daemons build either way, and `cargo xtask install` names which one it built.

| build | dispatcher | serves |
|---|---|---|
| default | `mcps/libs/src/rpc_legacy.rs` | OpenCode, and Claude Code by its fallback |
| `--modern` | `mcps/libs/src/rpc.rs` | Claude Code only |

- **The default is the older protocol, because it is the only build a client here reaches unaided.**
  As tested on 2026-08-21; every version below is what was current that day, and the date is part
  of the evidence.
  OpenCode 1.18.19, the latest release, pins `2025-11-25`: the new protocol ships in the v2 SDK packages,
  and OpenCode uses v1. Claude Code 2.1.238 implements the new protocol, but it sends `initialize` and
  does not probe unless `MCP_PROTOCOL_NEGOTIATION=auto` is set; 2.1.237 probed by default, and the
  release changed it. So `--modern` reaches neither client out of the box today. `cargo xtask verify`
  re-checks that against the clients you have, which this paragraph, in time, will not.
- **Neither dispatcher asks which protocol a request is using.** The build has already decided, so there
  is no era test, no question about a missing `_meta`, and no branch in the request path.
- **No backend source differs between the two, and no backend reads the feature.** A backend still
  declares a literal and a function. The test suite proves it, because it must pass both ways.
- **When OpenCode ships the v2 SDK, make `modern` the default, then delete `rpc_legacy.rs` and the
  feature.** The condition is recorded at the top of that file. It is a small piece of code that exists
  because a client lags, with its removal condition written next to it.

### Measured, not guessed

Release build on one laptop, 2026-08-20. The `mcpcat` row was re-measured on 2026-08-21, before we
removed it, and the binaries row on 2026-08-30, when `mcps/bowser` arrived and
made the TLS in `net` optional. That row is the whole argument for the `tls` feature: `bowserd` speaks
to Chrome on this machine and is 1.3 MB smaller than it would be linking rustls to reach nobody. The perf test in `mcps/examples/demo/tests/daemon.rs` re-measures the round
trip and fails if it regresses past a millisecond.

| | |
|---|---|
| `tools/call` round trip, through the whole path | **46 microseconds**, and 55 on the `--modern` build |
| daemon, idle, two doors open | **2.5 MB** RSS (0.6 MB PSS) |
| `ncat -U`, per open connection | **2.9 MB** PSS (7.9 MB RSS), 12 libraries |
| the same connection through `socat -t60` | 1.3 MB PSS (4.0 MB RSS), 8 libraries |
| the same connection through our removed `mcpcat` | 0.5 MB PSS (2.2 MB RSS) |
| binaries | 0.66 MB a backend that reaches nobody, 1.07 MB one that speaks only to this machine, 2.2 to 2.4 MB one with TLS |
| for comparison, an MCP server on Node or Python | 30 to 150 MB |

PSS is the column to read: RSS counts shared library pages, and `ncat` links twelve of them. Those three
rows are the price of the stock relay: about 2.4 MB per open connection over our own. We pay it, so
that no relay code is ours to keep.

The first row also shows that transport cost is four orders of magnitude below the 10 to 100 ms of real
work in a tool call. That is why NDJSON over a socket, rather than HTTP, was never a performance decision.

### Dependencies

The `mcp` crate has one feature, `modern`, and each backend passes it through, so
`cargo test --workspace --features modern` reaches both builds. The feature adds no dependency, and no
backend reads it.

`mcps/libs` and every backend depend on **`serde_json`** and nothing else, and without its `derive` feature, so `syn`
never enters the build. That rule is about serde's derive macros only: `#[derive(Debug)]` is fine,
because it is built into the compiler and pulls in no crate.

`net/` is the one exception, and it is **`rustls`**, with `ring` rather than the default `aws-lc-rs`.
The reason is that `mcps/imap` and `mcps/caldav` send a password to a server on the internet on every
request, so the TLS has to be right, and hand-written OpenSSL FFI is not the place to be right about
certificate verification. It was measured against the alternatives before it was chosen: 1.17 MB of
binary and 1.85 MB PSS, against 2.63 MB PSS for OpenSSL through FFI and 2.86 MB for the same rustls with
`aws-lc-rs`. Fifteen crates come with it and none is `syn`. Certificates come from the machine's own
trust store rather than a bundle compiled in, so a CA the person added is trusted and nothing goes
stale. Only the backends that reach a server on the internet link it: the settings, the directories and
the keyring are in `mcp`, so a backend that talks to nobody gets those without a TLS stack.

**Which backends link it is now written down rather than implied.** `net`'s `tls` feature is off in the
workspace's dependency line and `mcps/caldav`, `mcps/imap`, `mcps/gdrive`, `mcps/teamup` and
`mcp-remote` each ask for it, so adding a backend makes you decide. `mcps/bowser` does not ask: it speaks to Chrome on this
machine and wants `b64` for the WebSocket handshake and `tz` for the times it reports. Building rustls
for a base64 encoder would be a megabyte for twenty lines.

`mcps/bowser` also reaches two programs outside this workspace, and both are worth naming here. It
runs **Chrome** and speaks its DevTools Protocol, which is the whole point of it. An Electron or CEF
app speaks it too, so `set_app` names one, an agent starts it beside the browser, and its windows
become tabs; Firefox and LibreWolf do not, so this backend cannot drive them. And it stops a
browser through **`kill`**, because sending a signal to a process group needs `libc` and this workspace
does not build it. That is the same trade `mcp::secret` makes when it reaches the keyring through
`secret-tool`.

`mcp-remote` opens the person's browser for an OAuth sign-in through **`xdg-open`**, the desktop's
own command for that. A machine without it opens nothing, and the sign-in URL is on standard error,
which the agent keeps in its log.

`net` also names **`ring`** directly, for `hash::sha256`, which `mcp-remote` uses for its OAuth
sign-in: `rustls` already builds it, so that line adds no crate.

`mcps/history` adds **`rusqlite`**, with `bundled`, for two jobs. Two of the four histories it reads
are SQLite files that belong to another program, and the search index is an FTS5 table: term lookup,
bm25 ranking and snippets come with FTS5, and `bundled` is what builds a SQLite that has it. Writing
those three by hand would be a worse idea than taking SQLite's word for them. `bundled` compiles
SQLite in, which wants the C compiler the workspace already needs for `ring`, keeps the daemon
independent of whichever SQLite the distribution ships, and brings no `syn`.

`mcps/history` adds **`ruzstd`** to read the Codex conversations that Codex compresses to
`.jsonl.zst`. It is a zstd decoder written in Rust, and with `default-features = false` and `std` it
brings no other crate: its default `hash` feature only verifies frame checksums, and a damaged line is
skipped anyway. The alternative, the `zstd` crate, binds the C library and builds it with `cc`.
Running the `zstd` command instead would make History depend on a program that the machine may not have.

`mcps/history` also runs **`rclone`** for its archive, the command line that already mounts Google
Drive on this machine. It copies and checks files on any remote that the person's own rclone
configuration names, so History needs no Google client, no TLS, and no secret of its own. It is the
same trade that `mcp::secret` makes with `secret-tool`. It runs `opencode session delete` to remove an
archived OpenCode conversation, so it never writes OpenCode's database.

`mcps/botparty` uses Python with `websocket-client` for the local Codex app-server connection.
The native API uses WebSocket frames over a Unix socket. The adapter handles session discovery and message admission.
It reads session metadata, not transcripts, and preserves the harness's model, sandbox, and approval settings.
OpenCode loads a local JavaScript plugin that uses its native queue and steering APIs.
These integrations are MCP clients. They do not replace the stock relay used by agent registrations.

Adding any dependency needs a paragraph here saying why, and a lib may never depend on a backend.
`ui/` is the only directory with `node_modules`, and nothing in Rust may depend on it or need it to
run.
