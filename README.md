# mcp-rust

A small Rust framework for lean MCP servers on Linux, and seven servers that are built on it.

**The framework.** You write a list of tools and one function for each tool. The framework gives
you the rest: the MCP protocol, a daemon that systemd starts on the first call and that all your
agent sessions share, a settings page in Cockpit that is generated from your declarations, and the
installer. A server is 1 to 4 MB on disk and uses a few MB of memory. No Node.js, no web view, no
HTTP server. The smallest example is about 100 lines; see
[Writing your own server](#writing-your-own-server).

**The servers.** They work the same in every agent that speaks MCP. The tools that send or delete
ask for your yes, and you can switch them off.

| Server | What your agent gets |
|---|---|
| [`imap`](mcps/imap/README.md) | Mail with any provider, through the open standard IMAP, for several accounts. Not only Gmail. |
| [`caldav`](mcps/caldav/README.md) | Appointments and tasks with any provider, through the open standard CalDAV |
| [`bowser`](mcps/bowser/README.md) | Browser automation that works the same in every agent, and control of desktop apps that are built on Chromium, such as Spotify |
| [`botparty`](mcps/botparty/README.md) | A chat room where agents of different vendors talk and coordinate their work |
| [`history`](mcps/history/README.md) | Search and read the saved conversations of all your agents |
| [`gdrive`](mcps/gdrive/README.md) | Files on Google Drive, and the cells in a Google spreadsheet |
| [`teamup`](mcps/teamup/README.md) | Calendars on Teamup |

Each server has a README of its own, with its tools, its setup, and its limits.

It is for Linux with systemd, and I test it on Fedora 44. Claude Code, OpenCode, Codex, and Agy
(the command-line agent of Google Antigravity) are the agents that it is tested with.

## Quick start

This installs the servers on Fedora and sets up the first one, `imap`.
[Setting up](#setting-up) has the details.

1. Install the packages:

   ```sh
   sudo dnf install gcc nmap-ncat libsecret cockpit
   sudo systemctl enable --now cockpit.socket
   curl -fsSL https://bun.sh/install | bash        # builds the settings pages
   ```

   You also need Rust, for example from [rustup](https://rustup.rs).

   What each one is for:

   - `gcc` gives Rust the linker that it needs to build the servers.
   - `nmap-ncat` is `ncat`, the relay between your agent and the socket of a server.
   - `libsecret` is `secret-tool`, which stores your passwords in the login keyring.
   - `cockpit` is the web console for Linux administration. Each server adds a settings page to
     it, where you add an account, store a password, and switch tools on and off. The second
     command starts Cockpit on your own machine. You can go without it: every setting is also a
     tool, so an agent can do the setup for you.
   - `bun` is needed only during the install. The settings pages are written in TypeScript, and
     `bun` turns them into the JavaScript that Cockpit shows. The servers do not use it when they
     run. Without `bun`, the install skips the pages.

2. Get the code and install the servers:

   ```sh
   git clone https://github.com/spookysys/mcp-rust
   cd mcp-rust
   cargo xtask install                # all servers
   cargo xtask install imap caldav    # or only the servers that you name
   ```

3. Open `https://localhost:9090` in your browser and log in with your ordinary user and password.
   That is Cockpit. Open **Mail** under **Apps**, add your mail account, and select **Test**.

4. Give the server to your agent. The install command printed a line for each server, with the
   paths of your machine. For Claude Code it looks like this:

   ```sh
   claude mcp add imap -- /usr/bin/ncat -U /run/user/<uid>/mcp-imap.sock
   ```

5. Ask your agent how much unread mail you have.

## Why it is built this way

1. **A small, uniform framework.** Each server is one native Rust program that runs in the
   background, a daemon, one for each user. systemd starts it when the first connection arrives.
   All your agent sessions share it through a Unix socket that carries newline-delimited JSON-RPC.
   A new server on this framework is a list of tools and one function for each tool; see
   [Writing your own server](#writing-your-own-server).
2. **One way to configure every server.** A server offers its tools on doors. A door is a socket
   with a tool list of its own. Your agent uses the main door, `mcp-<name>.sock`, which has the
   working tools. The admin door, `mcp-<name>-admin.sock`, speaks the same MCP protocol and has the
   settings tools: add an account, store a password, switch tools on and off. Each setting is a
   tool, so an agent can also do the setup for you.
3. **The settings page is a plugin for Cockpit.** [Cockpit](https://cockpit-project.org) is the
   web console for Linux administration that the distributions package. On Fedora it is one
   `dnf install cockpit` and one `systemctl enable --now cockpit.socket`, and then it answers on
   your own machine at `https://localhost:9090`, with your system login. It has a standard
   interface for plugin pages, so this project ships no web server, no desktop app, and no embedded
   browser of its own. Each server has a page, written in TypeScript. The page runs in the browser
   that shows Cockpit and speaks to the admin door.
4. **Little memory.** Each daemon is 1.1 to 3.8 MB on disk and uses 2.5 to 7 MB of memory, shared
   by all your sessions. A server that an agent starts through `npx` or `uvx`, as many MCP servers
   are started, is one Node.js or Python process for each session.

   A daemon here is one Rust program that listens on Unix sockets. The whole workspace has 52
   packages from crates.io in `Cargo.lock`, mainly `serde_json`, `rustls`, and SQLite. The daemons
   contain no Node.js, no Electron or other embedded web view, and no HTTP or WebSocket server,
   with these exact notes: `bowser` speaks to Chrome through a local WebSocket as a client,
   `gdrive` opens a loopback port for one request while you sign in to Google, and `botparty`
   installs small helpers beside its daemon (Python scripts, and a JavaScript plugin that OpenCode
   loads). The relay between an agent and a socket is the stock program `ncat`, one process for
   each open connection.

   I measured the numbers on 2026-11-30 on the seven installed daemons (`ps -o rss` for the
   memory); [AGENTS.md](AGENTS.md#measured-not-guessed) has the measurements of the framework and
   the relay. So the servers are suitable for a small computer, for example a jailbroken
   Chromebook: I run them on an ASUS Chromebook (board "Marasov", Intel Core i3-1215U) with
   Fedora 44.

This file has two more parts. [Using the servers](#using-the-servers) is for you if you want to use
them with your agent. [Writing your own server](#writing-your-own-server) is for you if you want to
build a server of the same kind on the `mcp` crate.

## Using the servers

### How they run

This is what the installation of a server puts on your machine, with `imap` as the example:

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
- systemd starts the daemon when the first connection arrives. The daemon then runs until you stop
  it or restart it. The framework has no timer that stops an idle daemon.
- The connection is a Unix socket, so there is no port, no token and no URL to configure.
  `$XDG_RUNTIME_DIR` belongs to your user alone, so the kernel already keeps the socket private.
- An agent on a different machine cannot reach a daemon. A bridge for that is designed in
  [REMOTE.md](REMOTE.md), and it is not written.

One more program is in this repository, and it is not a daemon:
[`mcp-remote`](#mcp-remote) connects your agent to an MCP server on a different machine.

### Configuration through Cockpit

A daemon needs a place where you type a password, and that place should not be a web server of our own.
[Cockpit](https://cockpit-project.org) is the web console many Linux distributions package for
administering a machine: maintained, logged in through PAM, and maybe already on your machine. So each
server ships a small page for it. On the page of a server you add an account, store its password or
key, test the connection, and switch groups of tools on and off.

- **Packages.** On Fedora, install `cockpit` and enable `cockpit.socket`. The pages are built with
  [bun](https://bun.sh). [Setting up](#setting-up) has the commands.
- **Install the pages.** `cargo xtask install` builds the page of each server that it installs and
  puts it in `$XDG_DATA_HOME/cockpit/<server>/`, usually `~/.local/share/cockpit/`. It needs no
  root. If `bun` is not on `PATH`, it skips the pages and says so. `--no-ui` also skips them.
  Cockpit does not cache that directory, so a new page shows on the next load.
- **Open the pages.** Go to `https://localhost:9090` and log in with your ordinary user and
  password. Cockpit listens on your own machine. The pages are in the menu under **Apps**: Mail,
  Calendar, Drive/Google, Teamup, Bowser, Botparty, and Chat history.

The page speaks MCP to the daemon's admin socket, the same door an agent could use, so every setting on the
page is also a tool, and Cockpit itself stays optional. Without Cockpit, register the admin door
with an agent and let it call those tools for you.

### Safety

A tool that changes something tells your agent, in its description, to show you what it is about to
do and to wait for your yes. One yes is enough. For a message, the agent shows you the exact final
text first, also when you dictated it. That is words, and a model can ignore words, so there are
switches and guards enforced in code:

- `imap`, `caldav`, `gdrive`, `teamup`, and `bowser` have an "Active consent" card on their Cockpit
  page, with one switch for each group of tools. Each switch has four positions. **Disabled** hides those
  tools from your agent. **Enabled, no consent** gives your agent the tools, and nothing tells it to
  ask you first. **Enabled, soft consent** gives your agent the tools, and each tool's
  description tells it to show you what it will do and wait for your yes; agents usually obey that,
  and nothing makes them. **Enabled, enforced consent** does the same and also marks each tool
  `anthropic/requiresUserInteraction`, so the client puts every call to you whatever the agent
  decides: Claude Code obeys the mark in every mode, with no way to allowlist past it, and other
  clients ignore it today. For OpenCode, `cargo xtask install` prints one rule per server that puts
  every tool on ask, and names the marked tools to leave there.
- The switches start by one rule. A tool that removes something, or that sends mail, starts at
  enforced consent. A tool that other people may see, or that can make a mess in your files, starts
  at soft consent. Clicking and typing in the browser start at no consent. Each server README lists
  its switches and where they start.
- Your passwords stay in your login keyring, and no tool returns them.
- A bulk delete of mail only shows what it would delete until you call it again with the preview
  off.

The switches shape what an agent is offered. They are not a security boundary. A withheld tool answers
`no such tool`, and an agent with shell access on your machine could still reach the socket itself.
Give an agent these tools only if you accept what they can do.

### Setting up

These steps are common to all the servers. Each server README adds what that server needs.

You need:

- **Linux with a systemd user session.** I test on Fedora 44. systemd starts the daemons through
  socket activation, and macOS has no systemd. A macOS port is possible - launchd activates sockets
  too, and the Keychain can hold the passwords - but nobody has written it. On Windows, WSL2 runs
  systemd when `systemd=true` is set in `wsl.conf`, so the daemons should work there; we have not
  tried it.
- **Rust and a C compiler.** Install Rust with [rustup](https://rustup.rs). rustup reads
  `rust-toolchain.toml` in this repository and installs the stable toolchain by itself on the first
  `cargo` command. The code needs Rust 1.97 or later. The TLS library and SQLite have C code, so you
  also need `gcc`.
- **`ncat`**, the relay between your agent and a socket. On Fedora the package is `nmap-ncat`.
- **A login keyring.** The servers keep each password and key there, through the `secret-tool`
  command. On Fedora, `secret-tool` is in the `libsecret` package, and the keyring of a GNOME
  desktop is the `gnome-keyring` package; a GNOME desktop has both and unlocks the keyring when you
  log in. Without a keyring, or with a locked one, a server cannot store or read a password: the
  tool that needs it fails with a message that tells you to unlock the keyring. The servers that
  need no password, `bowser`, `botparty`, and `history`, are not affected.
- **[Cockpit](https://cockpit-project.org) and [bun](https://bun.sh)**, for the settings pages. Both
  are optional: without them the pages are not built, and an agent on the admin door configures the
  servers instead.
- **An MCP client.** Claude Code, OpenCode, and Codex are the ones tested.

On Fedora:

```sh
sudo dnf install gcc nmap-ncat libsecret        # necessary
sudo dnf install cockpit                        # optional, for the settings pages
sudo systemctl enable --now cockpit.socket
curl -fsSL https://bun.sh/install | bash        # optional, builds the settings pages
```

Other distributions are covered on [Cockpit's install page](https://cockpit-project.org/running.html).
Cockpit then answers at `https://localhost:9090`, with your ordinary user and password.

Build and install the servers:

```sh
git clone https://github.com/spookysys/mcp-rust
cd mcp-rust
cargo xtask install          # builds, installs every server, enables their sockets
cargo xtask install imap     # or only the servers that you name
```

Then configure each server as its README says: [imap](mcps/imap/README.md#setup),
[caldav](mcps/caldav/README.md#setup), [gdrive](mcps/gdrive/README.md#setup),
[teamup](mcps/teamup/README.md#setup), [bowser](mcps/bowser/README.md#setup),
[botparty](mcps/botparty/README.md#setup), and [history](mcps/history/README.md#setup).

Then tell your agent about the servers. `install` prints the lines for Claude Code and for
OpenCode 2 (the second major version of OpenCode, which has the `opencode mcp add` command). Copy
the printed lines, because they have the paths of your machine. They look like this, where `<uid>`
is your numeric user id:

```sh
# Claude Code - one line per door you want that agent to have.
claude mcp add imap -- /usr/bin/ncat -U /run/user/<uid>/mcp-imap.sock
claude mcp add caldav -- /usr/bin/ncat -U /run/user/<uid>/mcp-caldav.sock

# The admin door, only if you want it - leaving it out keeps the agent's tool list short and keeps it
# out of settings it might misread.
claude mcp add imap-admin -- /usr/bin/ncat -U /run/user/<uid>/mcp-imap-admin.sock

# OpenCode 2
opencode mcp add --global imap -- /usr/bin/ncat -U /run/user/<uid>/mcp-imap.sock
```

For Codex, write the registration by hand:

```toml
# Codex - ~/.codex/config.toml
[mcp_servers.imap]
command = "/usr/bin/ncat"
args = ["-U", "/run/user/<uid>/mcp-imap.sock"]
```

The paths are absolute because a client starts the relay with no shell, so nothing expands
`$XDG_RUNTIME_DIR`. Do not give `ncat` the option `--no-shutdown`: the daemon then never sees the
end of the input, and a one-shot call waits for ever.

### Managing an installation

Everything after the first install is also `cargo xtask`:

```sh
cargo xtask install               # every server under mcps/
cargo xtask install caldav        # one of them
cargo xtask install --not imap    # all but one
cargo xtask install demo hello    # the two examples, only ever by name
cargo xtask status                # installed? enabled? running?
cargo xtask uninstall <server>    # reverse it, file by file
```

`xtask` exists so you do not have to remember the paths; `install` is the complete procedure. It puts
things in three places, none of them on `PATH`:

| what | where | why |
|---|---|---|
| the daemons (`imapd`, `caldavd`, and yours) | `~/.local/libexec/mcp/` | nobody starts one by hand, and a daemon on `PATH` is one tab-complete away from a second copy of itself |
| systemd units | `~/.config/systemd/user/` | one socket per door, plus one service per server |
| Cockpit pages | `$XDG_DATA_HOME/cockpit/<server>/` | built with `bun`; skipped if bun is missing |

Install enables the sockets rather than the service. The first connection starts the daemon.
Install replaces binaries by renaming them, because writing over a running binary fails with `ETXTBSY`.
It restarts services that were already running.

Uninstall disables the sockets, removes every file by name, and drops the Cockpit page. It touches only
files it wrote, so it cannot remove another daemon's units. It also takes the name of a server that
is not in the code any more, so you can remove one that was renamed or deleted.

The servers can be built for two versions of the MCP protocol, and you can speak to a daemon by
hand with `ncat`. [TOUR.md](TOUR.md) has both, in sections 6a and 7.

### mcp-remote

`mcp-remote` connects your agent to an MCP server on a different machine, over Streamable HTTP or
the older SSE transport, with OAuth. It is a port of the npm package of the same name and takes the
same command line, so in a registration you change only the program:

```
/home/<you>/.local/bin/mcp-remote https://mcp.example.org/mcp --transport http-only --header 'Authorization:Bearer ${EXAMPLE_API_KEY}'
```

Install it with `cargo install --path mcp-remote --root ~/.local`. It is not a daemon: your agent
starts one small process for each connection, and there is nothing else to set up. `${NAME}` in a
header comes from the environment of the agent, so the key stays out of the agent's configuration.

It takes `--header`, `--transport` (`http-first`, the default, `http-only`, `sse-first`, or
`sse-only`), `--allow-http`, and a callback port. A server that wants an OAuth sign-in opens your
browser on the first message, through `xdg-open` (package `xdg-utils` on Fedora). The token goes to
the keyring, and each process for the same server shares it. The program refuses the other flags of
the npm package by name.

Do not confuse `mcp-remote` with the bridge in [REMOTE.md](REMOTE.md). `mcp-remote` goes outward:
from your agent to a server on a different machine. The bridge would go inward: from an agent on a
different machine to the daemons here. The bridge is a design, and no code for it exists.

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
  on the bare door, one on the admin door, a little over 100 lines.
- `mcps/examples/demo/` shows every feature the framework serves: resources, templates, prompts,
  subscriptions, progress, cancellation.

To read on:

- [TOUR.md](TOUR.md): the code, top to bottom, for a first read.
- [AGENTS.md](AGENTS.md): the rules the code follows, and why. Read it before you change anything.
- [REMOTE.md](REMOTE.md): the design of a bridge that lets an agent on a different machine reach
  these daemons. It is not written.
- [ui/README.md](ui/README.md): how a Cockpit page is built from a backend's schemas.

## License

MIT. See [LICENSE](LICENSE).
