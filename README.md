# mcp-rust

A collection of unusually lightweight and fast MCP servers for Linux, and the runtime to build more.

The servers are written in Rust and run as systemd user daemons: `imap` for mail, `caldav` for
calendars and tasks.

Part of the reason it exists is control over your data. IMAP and CalDAV are open protocols for mail
and calendars. If your provider speaks them, and many do, your agent can work with your data where
it already is, at a provider you picked. These daemons run on your machine and connect your agent
straight to that provider: no service of ours, no integration platform, and no extra account sit in
between. One trade remains, and it is yours to
weigh: what your agent reads, it sends to the model behind it.

This file has two parts. [The MCP servers](#the-mcp-servers) is for using the mail and calendar
daemons with your agent. [Writing your own server](#writing-your-own-server) is for building a new
MCP server on the `mcp` crate.

## The MCP servers

Four servers are here today: `imap` for mail, `caldav` for calendars and tasks, `gdrive` for
Google Drive, and `browser` for a Chrome window and the desktop apps built on Chromium. This part
describes each of them, then how they run on your machine, how you set them up, and how you manage
the installation afterwards.

All of them work the same way underneath. The daemon keeps no copy of your data: every read asks
your server, so your agent always sees the mailbox and the calendar as they are right now.
Passwords go to the login keyring, and nothing reads one back out.

### imap

The `imap` server gives your agent mail on any IMAP server, and it can hold several accounts. Your
agent can read, search, file, reply, forward and send. It can follow a thread across folders, and it
can check a folder for spam and tell you why each message was flagged. For cleaning up in bulk there are three
sweep tools, and each shows you what it would delete before it deletes anything.

The checker explains itself so that you can disagree with it. Read its reasons before you let a
sweep act on them.

### caldav

The `caldav` server gives your agent access to your appointments and your to-dos, on any
CalDAV-compliant server. Your agent can list, add, change and remove them. Whole-day events and
repeating events work, and every time is written in your machine's own zone. To find the server, it follows the standard
`/.well-known/caldav` path and the paths Nextcloud, Baikal, Radicale and sabre/dav use.

Two limits to know. When your agent lists a window of days, a repeating event appears once, with the
start of the whole series; the daemon does not expand it into its occurrences, and a cancelled
occurrence is not shown. And a timed event is written with its zone's name and no `VTIMEZONE` block;
every server we tried accepts that, and a strict one may not.

### gdrive

The `gdrive` server gives your agent the files on your Google Drive and the cells in a Google
spreadsheet. Your agent can search files, read or download one, read a sheet and update a cell,
make a folder, and rename, move, trash and restore a file. Nothing is mirrored: every read is a
request to Google. You authorise it once, and the token goes to the keyring.

### browser

The `browser` server gives your agent a Chrome window this machine owns, driven over the DevTools
Protocol. Your agent reads a page as a list of what is on it, each thing with a handle, and it can
click, type, fill a form, choose in a dropdown, press keys, answer a dialog, run a script, and take
a screenshot. The window is signed into whatever its profile is signed into, so an agent acting
there acts as you. On the Browser page in Cockpit you decide which of the acting tools an agent
gets, and whether Claude Code must ask you before each call.

Every agent that connects shares that one window, and each works in a tab of its own. An agent
opens a tab, gives it a name, and names it on every call, so two agents in two tabs never move each
other off a page. Beside the browser, your agent can start a desktop app built on Chromium, such as
an Electron app or Spotify, once you have named it on the Browser page with its data directory.
The app starts signed in, and each of its windows is a tab like any other.

When a site refuses an automated browser, `sign_in` opens a plain window on the same profile, with
nothing attached, so you sign in by hand and the agent carries on with the session you made.

### How they run

This is what installing a server puts on your machine, with `imap` as the example:

```
Claude Code 1 ----> mcpcat ----.
Claude Code 2 ----> mcpcat ----+--------> mcp-imap.sock -----.
OpenCode      ----> mcpcat ----+                             |
Zed           ----> mcpcat ----'                             |
                                                             +----> imapd   (one per user, started
Cockpit page ----------------> mcp-imap-admin.sock ----------'               on the first connection)
```

`mcpcat` relays an agent's stdio to the daemon's Unix socket in `$XDG_RUNTIME_DIR`. Each socket is a
door with its own tools: agents get the mail tools on `mcp-imap.sock`, and the Cockpit page connects
to the admin door, `mcp-imap-admin.sock`, where the settings tools live. Both reach the same daemon.

- The daemon runs once per user. Every agent session on your machine talks to the same process, so
  your mail account is connected once, however many chats you have open.
- systemd starts the daemon when the first connection arrives, and the daemon may exit when it is
  idle. Nothing runs while nobody is asking.
- The connection is a Unix socket, so there is no port, no token and no URL to configure.
  `$XDG_RUNTIME_DIR` belongs to your user alone, so the kernel already keeps the socket private.
- The daemon idles at 2.5 MB of memory, and each session adds only the 0.5 MB relay. For
  comparison, on the same laptop, the reference TypeScript MCP server is a 73 MB Node process the
  moment it starts, and a client starts one per session. Public reports of stdio MCP setups reach
  hundreds of MB per process, and gigabytes per machine once sessions and servers multiply. The
  measurements behind our numbers, with their dates, are in [AGENTS.md](AGENTS.md).

### Configuration through Cockpit

A daemon needs a place where you type a password, and that place should not be a web server of our
own. [Cockpit](https://cockpit-project.org) is the web console many Linux distributions package for
administering a machine: maintained, logged in through PAM, and maybe already on your machine. So
each daemon ships a small page for it instead of a server: add an account, store its password, test
it. The page speaks MCP to the daemon's admin socket, the same door an agent could use, so every
setting on the page is also a tool, and Cockpit itself stays optional.

### A word on safety

Every tool that sends or deletes tells your agent, in its description, to show you what it is about
to do and to wait for your yes. That is words, and a model can ignore words, so there are switches
and guards enforced in code:

- The Mail page has an "Active consent" card, with one switch for sending and one for filing, which
  is deleting and moving. Each has three positions. **Disabled** hides those tools from your agent.
  **Enabled, soft consent** gives your agent the tools, and each tool's description tells it to show
  you what it will do and wait for your yes; agents usually obey that, and nothing makes them.
  **Enabled, enforced consent** marks each tool `anthropic/requiresUserInteraction`, so the client
  puts every call to you whatever the agent decides: Claude Code obeys the mark in every mode, with
  no way to allowlist past it, and other clients ignore it today. For OpenCode, `cargo xtask install`
  prints one rule per backend that puts every tool on ask, and names the marked tools to leave there.
- A bulk sweep only shows what it would delete until you call it again with the preview off, and
  `delete` moves messages to the trash where the server has one.

The switches shape what an agent is offered; they are not a security boundary. A tool that is
withheld answers `no such tool`, and an agent with shell access on your machine could still reach
the socket itself. Give an agent these tools only if you accept what they can do.

### Setting up

You need:

- Linux with a systemd user session. systemd starts the daemons through socket activation, and
  macOS has no systemd. A macOS port is possible - launchd activates sockets too, and the Keychain
  can hold the passwords - but nobody has written it. On Windows, WSL2 runs systemd when
  `systemd=true` is set in `wsl.conf`, so the daemons should work there; we have not tried it.
- Rust 1.97 or later.
- `secret-tool` from libsecret, and a login keyring that is unlocked when you log in. A GNOME
  desktop has both; on other desktops you may need to install them.
- [Cockpit](https://cockpit-project.org) and [bun](https://bun.sh), for the configuration pages.
  Both are optional: without them the pages are not built, and an agent on the admin door configures
  the daemons instead.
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
cargo xtask install          # builds, installs both daemons, enables their sockets
```

Open Cockpit, go to Mail, and add an account: name, server, user name, password. Press Test. The
Calendar page works the same way. Then tell your agent about the daemons; `install` prints these
lines for copying:

```sh
# Claude Code - one line per door you want that agent to have.
claude mcp add imap -- ~/.local/bin/mcpcat imap
claude mcp add caldav -- ~/.local/bin/mcpcat caldav

# The admin door, only if you want it - leaving it out keeps the agent's tool list short and keeps it
# out of settings it might misread.
claude mcp add imap-admin -- ~/.local/bin/mcpcat imap-admin
```

```jsonc
// OpenCode - ~/.config/opencode/opencode.jsonc
"mcp": {
  "imap": { "type": "local", "command": ["/home/you/.local/bin/mcpcat", "imap"] }
}
```

```toml
# Codex - ~/.codex/config.toml
[mcp_servers.imap]
command = "/home/you/.local/bin/mcpcat"
args = ["imap"]
```

### Managing an installation

Everything after the first install is also `cargo xtask`: which backends are installed, which
protocol they speak, and how to look at a running daemon.

```sh
cargo xtask install               # every backend under mcps/
cargo xtask install caldav        # one of them
cargo xtask install --not imap    # all but one
cargo xtask install demo hello    # the two examples, only ever by name
cargo xtask status                # installed? enabled? running?
cargo xtask uninstall <backend>   # reverse it, file by file
```

`xtask` exists so you do not have to remember the paths; `install` is the complete procedure.
It puts things in three places, none of them `PATH`:

| what | where | why |
|---|---|---|
| the daemons (`imapd`, `caldavd`, and yours) | `~/.local/libexec/mcp/` | nobody starts one by hand, and a daemon on `PATH` is one tab-complete away from a second copy of itself |
| `mcpcat` | `~/.local/bin/` | you type this one by hand, to examine a daemon |
| systemd units | `~/.config/systemd/user/` | one socket per door, plus one service per backend |
| Cockpit pages | `$XDG_DATA_HOME/cockpit/<backend>/` | built with `bun`; skipped if bun is missing |

Install enables the sockets and never the service: the first connection starts the daemon, and it may exit
when idle with nothing lost. Two things it does carefully: it replaces a binary by renaming over it,
because writing over a running process fails `ETXTBSY`, and it restarts whatever was already running
onto what was just built, so what runs is what you built.

Uninstall disables the sockets, removes every file by name, and drops the Cockpit page. It keeps
`mcpcat` as long as any remaining backend reaches through it, and it touches only files it wrote, so
it cannot remove another daemon's units.

**Which protocol it speaks.** MCP `2026-07-28` replaced the `initialize` handshake with per-request
metadata. The daemons build either way, and you install one:

```sh
cargo xtask install            # the initialize era - every client we tested can use this
cargo xtask install --modern   # MCP 2026-07-28 - Claude Code only, until OpenCode catches up
```

We default to the older protocol because it is the one every client we tested can use unaided.
OpenCode pins `2025-11-25`. Claude Code implements the new one, but 2.1.238 sends `initialize` unless
`MCP_PROTOCOL_NEGOTIATION=auto` is set. No backend source differs between the two builds, and the
test suite passes both ways. `cargo xtask verify` asks the clients themselves: it installs each build
in turn and checks that every door connects from Claude Code and OpenCode. Your own client
configuration is never written.

**Talking to a daemon by hand.** `mcpcat` is also the debug client: everything you pipe in reaches
the daemon, and everything it answers comes back out.

```sh
echo '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | mcpcat imap
```

Stock tools do the same work, and `mcpcat -U <socket>` accepts the `ncat` spelling:

```sh
S=$XDG_RUNTIME_DIR/mcp-imap.sock
echo '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | ncat -U "$S"
echo '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | socat -t60 STDIO "UNIX-CONNECT:$S"
```

Give `socat` the `-t60` option: without it, `socat` closes the connection 0.5 seconds after the input
ends, and a tool that takes longer loses its result. Do not use `ncat --no-shutdown`: the daemon then
never sees the end of the input, and the command waits forever. One behaviour that looks wrong and is
not: a one-shot pipe closes its write half the moment the input ends, so a `mcp://status` read
through it can answer `"connections": 0`. By the time the answer was computed, the asking connection
had gone.

## Writing your own server

This part is for building a new MCP server on the `mcp` crate. The short version: a server declares
its doors and tools as constants, writes a function per tool, and calls `mcp::run`. The crate does
the rest: the sockets, both protocol versions, resources, prompts,
subscriptions, pagination, cancellation. The Cockpit page is generated from the same declarations, so
a new setting is a schema property in Rust, never a line of HTML.

A server serves one or more doors, and each door is its own MCP: a socket, and the tools declared on
it. An agent registers against the door it should have, and one that needs two registers twice. We
sort tools onto doors by what they do to the world, so a door with no network-reaching tool cannot be
made to wait on a network.

Two examples exist to be copied:

- `mcps/examples/hello/` is tools and nothing else, which is all that many MCP servers need: two tools on
  the bare door, one on the admin door, about 100 lines.
- `mcps/examples/demo/` shows every feature the runtime serves: resources, templates, prompts,
  subscriptions, progress, cancellation.

To read on:

- [TOUR.md](TOUR.md): the code, top to bottom, for a first read.
- [AGENTS.md](AGENTS.md): the rules the code follows, and why. Read it before you change anything.
- [ui/README.md](ui/README.md): how a Cockpit page is built from a backend's schemas.

## License

MIT. See [LICENSE](LICENSE).
