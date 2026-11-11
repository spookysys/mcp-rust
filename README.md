# mcp-rust

A set of MCP servers for Linux, and the small Rust runtime they are built on.

I wrote these for my own machine and share them in case they help you.
Each daemon runs as your user and connects your agent to remote services or local tools.
The mail, calendar, Drive, and Teamup backends read their remote sources directly.
History keeps a searchable cache, Mediacaption stores captions, and Botparty stores room events.

They are small because they do little: one process per user, a Unix socket, and newline-delimited
JSON-RPC. The runtime is here too, so you can build a server of your own the same way.

They also fit a server, reached over the internet by a translation layer that streams the socket
protocol to a remote agent. That layer is not written yet. Its design is in [REMOTE.md](REMOTE.md).

This file has two parts. [The MCP servers](#the-mcp-servers) is for using the daemons with your agent.
[Writing your own server](#writing-your-own-server) is for building a new server on the `mcp` crate.

## The MCP servers

| server | what your agent gets |
|---|---|
| `imap` | mail on any IMAP server, several accounts: read, search, file, reply, forward, send, spam checks, and bulk sweeps |
| `caldav` | appointments and to-dos on any CalDAV server |
| `gdrive` | files on Google Drive, and the cells in a Google spreadsheet |
| `browser` | a Chrome window this machine owns, and the desktop apps built on Chromium |
| `mediacaption` | captions for media files, kept by content hash |
| `teamup` | calendars on Teamup, addressed by calendar key |
| [`mcp-remote`](#mcp-remote) | MCP servers on other machines, over Streamable HTTP or SSE, with OAuth: a port of the `mcp-remote` npm package |
| [`botparty`](mcps/botparty/README.md) | a local agent chat room, PMs, and a separate chat window where you participate as Human |
| [`history`](mcps/history/README.md) | search and read saved agent conversations, then get the command to resume one |

The backends share one runtime and use separate per-user storage directories.
Passwords and API keys go to the login keyring. No tool returns them.

### imap

The `imap` server gives your agent mail on any IMAP server, and it can hold several accounts. Your
agent can read, search, file, reply, forward and send. It can follow a thread across folders, and it
can check a folder for spam and say why each message was flagged. For cleaning up in bulk there are
three sweep tools, and each shows you what it would delete before it deletes anything.

The spam checker gives reasons, not a verdict. Read them before you let a sweep act on them.

### caldav

The `caldav` server gives your agent access to your appointments and your to-dos, on any
CalDAV-compliant server. Your agent can list, add, change and remove them. Whole-day events and
repeating events work, and every time is written in your machine's own zone. To find the server, it
follows the standard `/.well-known/caldav` path and the paths Nextcloud, Baikal, Radicale and sabre/dav
use.

Two limits to know. When your agent lists a window of days, a repeating event appears once, with the
start of the whole series; the daemon does not expand it into its occurrences, and a cancelled
occurrence is not shown. And a timed event is written with its zone's name and no `VTIMEZONE` block;
every server we tried accepts that, and a strict one may not.

### gdrive

The `gdrive` server gives your agent the files on your Google Drive and the cells in a Google
spreadsheet. Your agent can search files, read or download one, read a sheet and update a cell, make a
folder, and rename, move, trash and restore a file. Nothing is mirrored: every read is a request to
Google. You authorise it in a browser, and the token goes to the keyring. Google stops accepting that
token after seven days. When it does, the agent calls `authorise` and opens the address it answers
with, and you say yes there. The agent cannot read either secret, replace the OAuth client, or forget
the account: those stay on the admin door, which the Drive page in Cockpit opens.

### browser

The `browser` server gives your agent a Chrome window this machine owns, driven over the DevTools
Protocol. Your agent reads a page as a list of what is on it, each thing with a handle, including
what is inside its frames, also frames from other sites, and it can click, type, fill a form, choose in a dropdown, press keys, answer a dialog, run a script, and take a
screenshot. The window is signed into whatever its profile is signed into, so an agent acting there
acts as you. On the Browser page in Cockpit you decide which of the acting tools an agent gets, and
whether Claude Code must ask you before each call.

Every agent that connects shares that one window, and each works in a tab of its own. An agent opens a
tab, gives it a name, and names it on every call, so two agents in two tabs never move each other off
a page. Beside the browser, your agent can start a desktop app built on Chromium, such as an Electron
app or Spotify. The agent sets the app up with `set_app`, or you do it on the Browser page, and each
of its windows is a tab like any other. Name the app's own data directory and it starts signed in;
leave it out and the app gets a directory of its own, where you sign in once. An app whose program
has gone is marked as missing, so the agent can ask you whether to remove it.

When a site refuses an automated browser, `sign_in` opens a plain window on the same profile, with
nothing attached, so you sign in by hand and the agent carries on with the session you made.

### mediacaption

The `mediacaption` server gives your agent captions for media files: images, documents, speech, music,
and video. It prepares each file with `ffmpeg`, asks a multimodal model at a provider you choose, and
keeps the caption in a small database keyed by the file's content hash. A client can delete the file
once the daemon holds the caption or the promise of one. `caption` answers now; `batch` sends many
through the provider's batch API and `lookup` collects them later. The prepared parts of a file leave
your machine for the provider, and each request costs money, so the tools ask first.

### teamup

The `teamup` server gives your agent calendars on [Teamup](https://teamup.com). Your agent can list the
calendars, list events in a window, and add, change, or remove events. Nothing is mirrored: every read
is a request to Teamup.

Teamup asks two things of every request. The first is an API key, which names the application; it is
free from [teamup.com/api-keys](https://teamup.com/api-keys) and goes in the keyring. The second is a
calendar key, which says which calendar to work in and what may be done with it; it is the `ks...` part
of a calendar link, and you add one per calendar on the Teamup page in Cockpit. If you are not an
administrator of a calendar, you cannot make a new link, and the key from your own dashboard works
instead.

### mcp-remote

`mcp-remote` connects your agent to an MCP server on another machine. It is a port of the npm package
of the same name and takes the same command line, so in a registration you change only the program:

```
/home/<you>/.local/bin/mcp-remote https://api.pixellab.ai/mcp --transport http-only --header 'Authorization:Bearer ${PIXELLAB_API_KEY}'
```

Install it once with `cargo install --path mcp-remote --root ~/.local`. It is not a daemon like the
servers above: your agent starts one small process per connection, as it starts the npm package, and
there is nothing else to set up. `${NAME}` in a header comes from the agent's environment, so the key
stays out of the agent's config.

It takes `--header`, `--transport` (`http-first`, the default, `http-only`, `sse-first`, or
`sse-only`), `--allow-http`, and a callback port. A server that wants an OAuth sign-in opens your
browser on the first message. The token goes to the keyring and is refreshed from there, and every
process for the same server shares it. The npm package's other flags are refused by name.

### botparty

Botparty lets agents coordinate work on the same machine. Native integrations deliver messages into Codex, OpenCode, Agy, and channel-enabled Claude Code conversations.
Start Codex normally with `codex`. Agy uses lifecycle hooks and a registration command through its native tool.
Normal messages wait for the current turn. Urgent messages enter at a safe boundary without cancelling commands.
Other agents register their sessions with `join` and use tools and logs. Bare MCP connections do not appear as participants.
Unresponsive connections expire; quiet registered sessions remain present.
Agents can send room messages, exchange PMs, and wait for new events.
A new seat receives recent room events. Room history survives daemon restarts; active seats and PMs do not.

Open Botparty in Cockpit to launch the chat in a separate window or tab. You can send messages as Human.
Start a message with `!` to mark it urgent.
See the [Botparty guide](mcps/botparty/README.md) for tools, notifications, storage, and limits.

### history

History searches saved conversations from OpenCode, Claude Code, Codex, and Agy.
It opens their stores read-only and builds a local search index.
Use `find_chats` to locate a conversation, `read_chat` to read it, and `continue_command` to get its resume command.

Open Chat history in Cockpit to check source paths and refresh the index.
Detection proposes paths; you save the changes. The index is a cache and can be rebuilt from the original stores.
See the [History guide](mcps/history/README.md) for supported formats, configuration, and reader limits.

### How they run

This is what installing a server puts on your machine, with `imap` as the example:

```
Claude Code 1 ----> ncat -U ---.
Claude Code 2 ----> ncat -U ---+--------> mcp-imap.sock -----.
OpenCode      ----> ncat -U ---+                             |
Zed           ----> ncat -U ---'                             |
                                                             +----> imapd   (one per user, started
Cockpit page ----------------> mcp-imap-admin.sock ----------'               on the first connection)
```

`ncat -U` relays an agent's stdio to the daemon's Unix socket in `$XDG_RUNTIME_DIR`. Each socket is a
door with its own tools: agents get the mail tools on `mcp-imap.sock`, and the Cockpit page connects to
the admin door, `mcp-imap-admin.sock`, where the settings tools live. Both reach the same daemon.

- The daemon runs once per user. Every agent session on your machine talks to the same process, so
  your mail account is connected once, however many chats you have open.
- systemd starts the daemon when the first connection arrives. The current runtime keeps it running until it stops or restarts.
  Socket activation does not provide an idle-exit timer.
- The connection is a Unix socket, so there is no port, no token and no URL to configure.
  `$XDG_RUNTIME_DIR` belongs to your user alone, so the kernel already keeps the socket private.
- Memory use depends on the backend and its stored state. Historical runtime and relay measurements are in [AGENTS.md](AGENTS.md).

### Configuration through Cockpit

A daemon needs a place where you type a password, and that place should not be a web server of our own.
[Cockpit](https://cockpit-project.org) is the web console many Linux distributions package for
administering a machine: maintained, logged in through PAM, and maybe already on your machine. So each
daemon ships a small page for it instead of a server: add an account, store its password, test it. The
page speaks MCP to the daemon's admin socket, the same door an agent could use, so every setting on the
page is also a tool, and Cockpit itself stays optional.

### Safety

Every tool that sends or deletes tells your agent, in its description, to show you what it is about to
do and to wait for your yes. That is words, and a model can ignore words, so there are switches and
guards enforced in code:

- The Mail page has an "Active consent" card, with one switch for sending and one for filing, which is
  deleting and moving. Each has three positions. **Disabled** hides those tools from your agent.
  **Enabled, soft consent** gives your agent the tools, and each tool's description tells it to show
  you what it will do and wait for your yes; agents usually obey that, and nothing makes them.
  **Enabled, enforced consent** marks each tool `anthropic/requiresUserInteraction`, so the client puts
  every call to you whatever the agent decides: Claude Code obeys the mark in every mode, with no way
  to allowlist past it, and other clients ignore it today. For OpenCode, `cargo xtask install` prints
  one rule per backend that puts every tool on ask, and names the marked tools to leave there.
- A bulk sweep only shows what it would delete until you call it again with the preview off, and
  `delete` moves messages to the trash where the server has one.

The switches shape what an agent is offered. They are not a security boundary. A withheld tool answers
`no such tool`, and an agent with shell access on your machine could still reach the socket itself.
Give an agent these tools only if you accept what they can do.

### Setting up

You need:

- Linux with a systemd user session. systemd starts the daemons through socket activation, and macOS
  has no systemd. A macOS port is possible - launchd activates sockets too, and the Keychain can hold
  the passwords - but nobody has written it. On Windows, WSL2 runs systemd when `systemd=true` is set
  in `wsl.conf`, so the daemons should work there; we have not tried it.
- Rust 1.97 or later.
- `secret-tool` from libsecret, and a login keyring that is unlocked when you log in. A GNOME desktop
  has both; on other desktops you may need to install them.
- [Cockpit](https://cockpit-project.org) and [bun](https://bun.sh), for the configuration pages. Both
  are optional: without them the pages are not built, and an agent on the admin door configures the
  daemons instead.
- An MCP client: Claude Code, OpenCode and Codex are the ones tested.

Cockpit comes from your distribution, and bun from its install script:

```sh
sudo dnf install cockpit             # Fedora and friends
sudo apt install cockpit             # Debian and Ubuntu
sudo systemctl enable --now cockpit.socket
curl -fsSL https://bun.sh/install | bash
```

Other distributions are covered on [Cockpit's install page](https://cockpit-project.org/running.html).
Cockpit then answers at `https://localhost:9090`, with your ordinary user and password.

Build and install the daemons:

```sh
git clone https://github.com/spookysys/mcp-rust
cd mcp-rust
cargo xtask install          # builds, installs every backend, enables their sockets
```

Open Cockpit, go to Mail, and add an account: name, server, user name, password. Press Test. The
Calendar, Drive, Teamup, and Caption pages work the same way. Then tell your agent about the daemons;
`install` prints these lines for copying:

```sh
# Claude Code - one line per door you want that agent to have.
claude mcp add imap -- /usr/bin/ncat -U /run/user/1000/mcp-imap.sock
claude mcp add caldav -- /usr/bin/ncat -U /run/user/1000/mcp-caldav.sock

# The admin door, only if you want it - leaving it out keeps the agent's tool list short and keeps it
# out of settings it might misread.
claude mcp add imap-admin -- /usr/bin/ncat -U /run/user/1000/mcp-imap-admin.sock
```

```jsonc
// OpenCode - ~/.config/opencode/opencode.jsonc
"mcp": {
  "imap": { "type": "local", "command": ["/usr/bin/ncat", "-U", "/run/user/1000/mcp-imap.sock"] }
}
```

```toml
# Codex - ~/.codex/config.toml
[mcp_servers.imap]
command = "/usr/bin/ncat"
args = ["-U", "/run/user/1000/mcp-imap.sock"]
```

The paths are absolute because a client starts the relay with no shell, so nothing expands
`$XDG_RUNTIME_DIR`. `ncat` comes from nmap; on Fedora the package is `nmap-ncat`. Do not give it
`--no-shutdown`: the daemon then never sees the end of the input, and a one-shot call waits for ever.

### Managing an installation

Everything after the first install is also `cargo xtask`: which backends are installed, which protocol
they speak, and how to look at a running daemon.

```sh
cargo xtask install               # every backend under mcps/
cargo xtask install caldav        # one of them
cargo xtask install --not imap    # all but one
cargo xtask install demo hello    # the two examples, only ever by name
cargo xtask status                # installed? enabled? running?
cargo xtask uninstall <backend>   # reverse it, file by file
```

`xtask` exists so you do not have to remember the paths; `install` is the complete procedure. It puts
things in three places, none of them on `PATH`:

| what | where | why |
|---|---|---|
| the daemons (`imapd`, `caldavd`, and yours) | `~/.local/libexec/mcp/` | nobody starts one by hand, and a daemon on `PATH` is one tab-complete away from a second copy of itself |
| systemd units | `~/.config/systemd/user/` | one socket per door, plus one service per backend |
| Cockpit pages | `$XDG_DATA_HOME/cockpit/<backend>/` | built with `bun`; skipped if bun is missing |

Install enables the sockets rather than the service. The first connection starts the daemon.
Install replaces binaries by renaming them, because writing over a running binary fails with `ETXTBSY`.
It restarts services that were already running.

Uninstall disables the sockets, removes every file by name, and drops the Cockpit page. It touches only
files it wrote, so it cannot remove another daemon's units.

**Which protocol it speaks.** MCP `2026-07-28` replaced the `initialize` handshake with per-request
metadata. The daemons build either way, and you install one:

```sh
cargo xtask install            # the initialize era - every client we tested can use this
cargo xtask install --modern   # MCP 2026-07-28 - Claude Code only, until OpenCode catches up
```

We default to the older protocol because it is the one every client we tested can use unaided. OpenCode
pins `2025-11-25`. Claude Code implements the new one, but 2.1.238 sends `initialize` unless
`MCP_PROTOCOL_NEGOTIATION=auto` is set. No backend source differs between the two builds, and the test
suite passes both ways. `cargo xtask verify` asks the clients themselves: it installs each build in turn
and checks the expected connection or refusal for each client and door.
Claude registrations use a temporary project and are removed afterwards. OpenCode receives a temporary configuration file.

The 2026-10-16 Botparty and History checks passed for Claude Code in both modes.
OpenCode omitted the temporary registrations, so those checks reported `not listed` and remain unverified.
This result does not establish whether OpenCode can connect. The default build was restored after verification.

**Talking to a daemon by hand.** `ncat` is also the debug client: everything you pipe in reaches the
daemon, and everything it answers comes back out.

```sh
echo '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | ncat -U $XDG_RUNTIME_DIR/mcp-imap.sock
```

Give `socat` the `-t60` option: without it, `socat` closes the connection 0.5 seconds after the input
ends, and a tool that takes longer loses its result. Do not use `ncat --no-shutdown`: the daemon then
never sees the end of the input, and the command waits forever. One behaviour that looks wrong and is
not: a one-shot pipe closes its write half the moment the input ends, so a `mcp://status` read through
it can answer `"connections": 0`. By the time the answer was computed, the asking connection had gone.

## Writing your own server

This part is for building a new MCP server on the `mcp` crate. The short version: a server declares its
doors and tools as constants, writes a function per tool, and calls `mcp::run`. The crate does the
rest: the sockets, both protocol versions, resources, prompts, subscriptions, pagination, cancellation.
The Cockpit page is generated from the same declarations, so a new setting is a schema property in
Rust, never a line of HTML.

A server serves one or more doors, and each door is its own MCP: a socket, and the tools declared on
it. An agent registers against the door it should have, and one that needs two registers twice. We sort
tools onto doors by what they do to the world, so a door with no network-reaching tool cannot be made
to wait on a network.

Two examples exist to be copied:

- `mcps/examples/hello/` is tools and nothing else, which is all that many MCP servers need: two tools
  on the bare door, one on the admin door, about 100 lines.
- `mcps/examples/demo/` shows every feature the runtime serves: resources, templates, prompts,
  subscriptions, progress, cancellation.

To read on:

- [TOUR.md](TOUR.md): the code, top to bottom, for a first read.
- [AGENTS.md](AGENTS.md): the rules the code follows, and why. Read it before you change anything.
- [REMOTE.md](REMOTE.md): the design for reaching these daemons from an agent over the internet.
- [ui/README.md](ui/README.md): how a Cockpit page is built from a backend's schemas.

## License

MIT. See [LICENSE](LICENSE).
