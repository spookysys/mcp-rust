# Bowser

Bowser is browser automation for agents. It works the same in every agent that speaks MCP,
whether or not that agent has a browser tool of its own.

It also controls desktop apps that are built on Chromium, such as Spotify. Each app appears as one
more tab.

The daemon starts a Chrome that you installed and drives it through the Chrome DevTools Protocol
(CDP). All your agents share that one window, and each agent works in a tab of its own. The window
keeps its logins in a profile, so a site that you signed in to stays signed in for the next agent.

This server has no dependency on Playwright or Node. The protocol is JSON over a local WebSocket,
and the daemon speaks it directly.

A note on the name: an MCP server called `browser` collides easily with the browser tools that
agents and other MCP servers bring. So this server is `bowser`. Also, I like Super Mario. The
socket is `mcp-bowser.sock`, and your agent lists the server as `bowser`. The tools and settings
that act on the browser still say "browser", such as `set_browser`, `stop_browser`, and the
settings file `browser.json`.

## Its weakness, plainly

The daemon controls Chrome through the debugging protocol. Some websites detect a browser that is
controlled this way, and they block it. For example, Facebook does not let you log in.

Agents such as Claude and Codex have a browser extension as an alternative. An extension works in
your normal browser, and websites do not detect it. For a site that blocks this server, the
extension is the better tool.

This server still works on many sites, and it has many functions: it reads a page as a list with
handles, also in frames from other sites, it fills forms, uploads files, reads the console and the
network log, runs scripts, and drives Electron apps.

`sign_in` helps with one case: a site that refuses only the sign-in. It opens a normal browser
window on the same profile, with no debugging port. You sign in by hand and close the window. Then
the agent continues with the session that you made. It does not help when a site blocks the
controlled browser after the sign-in.

## What your agent gets

The page door, `mcp-bowser.sock`:

| Tool | Use | Switch |
|---|---|---|
| `snapshot`, `find` | Read the page as a list; each item has a handle such as `e7` | Always offered |
| `screenshot` | Write a picture of the page to disk and return the path | Always offered |
| `console_messages`, `network_requests` | Read what the page printed and what it requested | Always offered |
| `wait_for` | Wait until the page shows a text, or stops showing it | Always offered |
| `sign_in` | Give the browser to you for a sign-in by hand | Always offered |
| `tabs` | List, open, and close tabs | `acting` |
| `navigate`, `navigate_back` | Open a page, go back | `acting` |
| `click`, `hover`, `type`, `fill_form`, `select_option`, `press_key`, `upload` | Act on the page | `acting` |
| `handle_dialog`, `resize` | Answer a dialog, change the window size | `acting` |
| `apps`, `set_app`, `remove_app` | Start, stop, and set up a desktop app | `acting` |
| `evaluate` | Run JavaScript in the page | `scripting` |

The admin door, `mcp-bowser-admin.sock`, is for you and the Bowser page in Cockpit:

| Tool | Use |
|---|---|
| `set_browser` | Set the program, the profile directory, and whether the window shows |
| `set_app`, `remove_app` | Set up or forget a desktop app |
| `offer_tools` | Set the `acting` switch and the `scripting` switch |
| `sign_in` | The same tool as on the page door |
| `stop_browser` | Close the browser and each app that runs |

## Setup

You configure this server on its **Bowser** page in Cockpit. The
[main README](../../README.md#configuration-through-cockpit) tells you which packages Cockpit needs,
how the pages are installed, and how to open them.

First do the common steps in the [main README](../../README.md#setting-up). Then install this server:

```sh
cargo xtask install bowser
```

You need a browser that speaks the DevTools Protocol: Chrome, Chromium, or an Electron app. Firefox
and LibreWolf do not speak it, so this server cannot drive them.

The daemon looks for these programs, in this sequence:

1. `/usr/bin/google-chrome`
2. `/usr/bin/chromium`
3. `/usr/bin/chromium-browser`
4. `/usr/bin/google-chrome-canary`

On Fedora you have two choices:

```sh
sudo dnf install chromium               # from Fedora; installs /usr/bin/chromium-browser
sudo dnf install google-chrome-stable   # from the repository of Google
```

`google-chrome-stable` needs the Chrome repository of Google, `google-chrome.repo`, enabled on your
machine. We checked the two package names with `dnf repoquery` on Fedora 44 on 2026-11-30. To use a
different program, give its path to `set_browser`.

Register the page door with your agent. The install command prints the line.

## How it starts Chrome

The daemon starts the browser on the first tool call that needs it, with these options:

```
--remote-debugging-port=0 --user-data-dir=<profile> --no-first-run --no-default-browser-check
--window-size=<width>,<height> about:blank
```

- Port `0` lets Chrome select a free port. Chrome prints the port on its standard error, and only
  the daemon reads that. A fixed port would let each program on the machine drive the browser.
- The profile is `~/.local/share/mcp-bowser/profile`, unless you set a different one. The logins
  are there.
- The window shows when the daemon has a display (`WAYLAND_DISPLAY` or `DISPLAY`). Without a display
  the daemon adds `--headless=new`. You can set this with `set_browser`.
- The browser gets a process group of its own. The daemon stops the group when it stops. If the
  daemon was killed, the next start first stops the browser that it left. It stops only a process
  that names this profile and the debugging port option on its command line.

## Desktop apps

An Electron app or a CEF app speaks the same protocol. `set_app` gives one a name and its program.
`apps` starts it, and each of its windows is then a tab. If you name the data directory of the app,
it starts signed in. If you do not, the app gets a directory of its own, and you sign in one time.

## Configuration

The window is signed in as you. A click there is your click: it can send, buy, or delete. Thus each
tool that clicks, types, or runs a script tells the agent to show you an action that sends, posts,
buys, or deletes, and to get one yes from you first. An action that reaches nobody needs no yes.
You can tell the agent to act without showing. The agent then keeps to the scope that you named
and reports what it did.

`offer_tools` has two switches. `acting` starts at soft consent. `scripting` starts at enforced
consent, because `evaluate` can do everything that the page can do. Set `acting` to disabled to give
an agent a browser that it can read and not touch. The [main README](../../README.md#safety) explains the four positions.

| Data | Place |
|---|---|
| Browser and app settings | `~/.config/mcp-bowser/browser.json` |
| Switches | `~/.config/mcp-bowser/tools.json` |
| Browser profile | `~/.local/share/mcp-bowser/profile` |
| Profiles of apps without a named directory | `~/.local/share/mcp-bowser/apps/<name>` |
| Screenshots | `~/.cache/mcp-bowser`, unless the agent names a different directory |

## Limits

- Websites can detect the debugging protocol. See [Its weakness, plainly](#its-weakness-plainly).
- There is one browser for each user. While the `sign_in` window is open, the tools that need the
  browser answer that the profile is busy.
- An agent must name its tab when more than one tab is open. A call that names no tab is refused.
- A screenshot has no handles. The agent must use `snapshot` to click or type.
- Some OpenCode versions hide a part of the page tools from the agent. See
  [OPENCODE-TOOL-DROP.md](OPENCODE-TOOL-DROP.md).
