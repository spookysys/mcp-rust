# UI

One Bun and TypeScript source tree, built into one Cockpit package per backend. Only the output is split
per backend, so the shared `libs/` stay plain imports and one typecheck covers everything.

```sh
cd ui
bun run build     # builds into ~/.local/share/cockpit/<backend>/
bun run check     # typecheck (tsc --noEmit)
bun test          # form and view logic tests
```

Cockpit does not cache `$XDG_DATA_HOME/cockpit`, so a rebuilt page shows on the next load. No restart, no
root.

## The Cockpit boundary

`libs/transport.ts` is the only file that names `cockpit`. Everything above it sees a `Wire`: send a
JSON-RPC message, get messages back. So replacing Cockpit means rewriting that one file, plus a small
server-side WebSocket relay, and no view changes.

Two things follow from the daemon doing all the real work. There is no `cockpit.spawn`, because the page
runs nothing. There is no `cockpit.file`, because configuration goes through the admin door's tools. The
one thing that would not port is Cockpit's PAM login: a replacement would have to build its own front
door, and that would be worse than the system password against an audited codebase.

## What a backend gets

A free page, with no UI code: a status card, plus one form per tool on the admin door, each form built
from that tool's JSON Schema. One line gives you that:

```ts
page("hello", "Hello");
```

`examples/hello/main.ts` contains that line and nothing else. The page it gives you shows hello's name,
version and connection count, plus a form for `set_greeting` built from the schema of that tool.

For what a form cannot express - a live list, a message browser, a job log - add a bespoke view: a
callback that returns a node, placed after the status card. `examples/demo/main.ts` shows one. A new configuration
field is a new property in a tool's schema in Rust, never a line of HTML.

A list of records in the status, such as `accounts`, gets a panel when a page asks for one:
`recordPanel(mcp, status, tools, spec)` takes the heading, the status field, the argument that names
one record, and which tools add, update and act on it. The library draws it and guesses nothing;
which tool is which is knowledge that lives in the backend's page. `owned(spec)` lists those tools
for `page()`'s `own`, so they are not drawn a second time in the generic cards.

A schema arrives in name order, which is rarely the order a person reads in. A field with an
`order` number goes where that number puts it, after the required fields; clients that do not know
the key ignore it.

A form starts at the current state and sends what changed. Each field starts at what the status card
reports under the same name, then at the schema's `default`, then empty. On Apply, a field goes to the tool when
it differs from where it started, or when the schema requires it. So a setting the card shows as on is
shown as on in its form, an untouched box sends nothing, and a tool that reads absence as "keep" gets
exactly that. Name a status field the way the tool names its argument, and the form is right without a
line of page code.

A status list of records is a kind of thing a person keeps, and it gets a panel of its own. A list
`accounts` whose records each carry an `account` is that kind, and the tools named for it place
themselves: `add_account` is the form behind "New account" in the panel's dropdown, `update_account` is
the form behind an existing one, filled from its record, and any other `<verb>_account` is a button
beside the dropdown, asking twice when the tool says it destroys. Name each record's fields the way the
tools take them, and the Mail page gets its accounts panel from the names alone. Anywhere else a tool
takes an `account`, the box is a dropdown of the accounts. The status card shows such a list by name
only. Every tool not named for a record goes in a card under the heading the backend gave it with
`Tool::grouped`, folded under its title, in the order the backend declares them; a tool with no
heading goes under "Tools". At the foot of the page, a closed fold named "Information for developers"
opens each door the way an agent would and lists its handshake, tools, resources and prompts as
tables, from `libs/doors.ts`.

## Layout

| file | what it is |
|---|---|
| `libs/transport.ts` | the Cockpit boundary, the only file that names it |
| `libs/mcp.ts` | an MCP client, the same protocol the agents speak, so nothing exists twice |
| `libs/page.ts` | the free page |
| `libs/card.ts`, `libs/form.ts`, `libs/dom.ts` | the status card, the schema-to-form, and DOM without a framework |
| `libs/doors.ts` | the developers' fold: what each door serves, as tables |
| `libs/panel.ts` | a panel over a list of records: a picker, the form that applies, the buttons |
| `imap/` | the free page plus the accounts panel that backend draws itself |
| `history/` | source settings and index controls below the status card |
| `botparty/` | a chat launcher and a separate full-window chat, styled by `chat.css` |
| `examples/hello/` | one `page()` call and nothing else |
| `examples/demo/` | the free page plus a view of its own, for when a form is not enough |
| `<backend>/` | `main.ts`, `index.html`, `manifest.json` - one package each |

A page opens the admin door by convention, because that is where a backend puts its settings tools. Doors
do not nest. A view that needs another door opens a separate connection with `openDoor`.
History uses this for `refresh`, which belongs to the bare door.

## Two protocols

The daemon is built for one of two protocols - MCP `2026-07-28`, or the older `initialize` era - and
`cargo xtask install [--modern]` decides which. `libs/mcp.ts` probes, the same way Claude Code does: it
sends `server/discover`, and falls back to `initialize` on any error. So one page works against either
build, and no view above `libs/mcp.ts` knows a protocol exists.

## Botparty and History views

Botparty's main page opens `index.html?chat=1` in a separate window or tab.
The chat subscribes to `mcp://party` and sends messages through `human_say` on the admin door.
It filters recent events, maintains a recipient list, and preserves failed drafts.
A departed recipient stays selected, so a draft PM cannot become a room message.

History draws source settings and index controls in `history/panel.ts`.
Detection fills fields without saving them. Save sends changed rows to `set_client`.
Status updates refresh untouched fields and preserve unsaved edits. The index panel shows progress and errors.
`history/panel.test.ts` covers the functions that select rows to save and paths to propose.

For a manual check, use synthetic histories and chat events. Check both protocol builds and reload after a daemon restart.
Confirm that Botparty opens outside the Cockpit frame and preserves a draft when its recipient leaves.
Confirm that History preserves an edited path during a status update and displays refresh errors.
