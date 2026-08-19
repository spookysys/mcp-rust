# ui

One Bun source tree, built into one Cockpit package per backend.

```sh
bun run build     # -> ~/.local/share/cockpit/<backend>/
bun run check     # typecheck (needs no node_modules)
```

`$XDG_DATA_HOME/cockpit` is deliberately **not cached** by Cockpit, so a rebuild shows up on the next
page load — no restart, no root, no cache-busting.

## The one rule

**`libs/transport.ts` is the only file that may mention `cockpit`.** Everything above it sees a `Wire`:
send a JSON-RPC message, get messages back. That is what keeps Cockpit replaceable — swapping it for
something of our own means rewriting that one file and adding a small WebSocket relay, with no change to
any view. So: no `cockpit.spawn` (the daemon does everything, never the page), no `cockpit.file`
(configuration goes through admin tools), and no Cockpit i18n.

What does not port is Cockpit's PAM login. A replacement has to build a front door, and it will be worse
than the system password checked against an audited codebase.

## Two levels of page

A backend gets the **free** page with no UI code at all — a status card, plus a form for each admin tool
generated from that tool's JSON Schema. `liebefechten/main.ts` is the whole of it:

```ts
page("liebefechten", "Liebefechten");
```

A **bespoke** view is for what a form cannot express — a live list, a message browser, a job log. It is
a callback that returns a node, so the free part still comes for free; see `botparty/main.ts`.

Adding a configuration field to a backend therefore means adding a property to a schema in Rust. No HTML.

## Layout

| | |
|---|---|
| `libs/transport.ts` | the Cockpit boundary, and the only file that knows it |
| `libs/mcp.ts` | an MCP client: the same protocol the agents speak, so nothing exists twice |
| `libs/page.ts` | the free page |
| `libs/card.ts` · `libs/form.ts` · `libs/dom.ts` | status card, schema→form, enough DOM to skip a framework |
| `<backend>/` | `main.ts`, `index.html`, `manifest.json` — one Cockpit package each |

A page opens the backend's **admin** socket, because the admin door is a superset and one connection is
therefore enough.
