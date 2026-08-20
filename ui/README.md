# ui

The web surface: one Bun/TypeScript source tree, built into one Cockpit package per backend.

```sh
bun run build     # -> ~/.local/share/cockpit/<backend>/
bun run check     # typecheck (tsc --noEmit; no node_modules needed)
```

Cockpit does not cache `$XDG_DATA_HOME/cockpit`, so a rebuilt page is visible on the next load - no
restart, no root, no cache-busting.

## The one rule

**Only `libs/transport.ts` may know Cockpit exists.** Everything above it sees a `Wire`: send a
JSON-RPC message, get messages back. That is the whole bet - replacing Cockpit means rewriting that one
file (plus a small WebSocket relay server-side) and no view changes. Consequences: no `cockpit.spawn`
(the daemon does everything, never the page), no `cockpit.file` (configuration flows through admin
tools), no Cockpit i18n. The one thing that does not port is Cockpit's PAM login; inventing a front
door for another host would be worse than the system password against an audited codebase.

## What a backend gets

A backend gets a **free page** with zero UI code: a status card plus one form per admin tool,
generated from that tool's JSON Schema. One line does it:

```ts
page("demo", "Demo");
```

Anything a form cannot express - a live list, a message browser, a job log - is a **bespoke view**: a
callback returning a node, added on top of the free page (`demo/main.ts`). Adding a configuration
field never touches HTML; it's one property in a tool's schema in Rust.

## Layout

| file | job |
|---|---|
| `libs/transport.ts` | the Cockpit boundary - the only file that knows it |
| `libs/mcp.ts` | an MCP client, same protocol the agents speak, so nothing exists twice |
| `libs/page.ts` | the free page |
| `libs/card.ts` `libs/form.ts` `libs/dom.ts` | status card, schema->form, DOM without a framework |
| `<backend>/` | `main.ts`, `index.html`, `manifest.json` - one package each |

A page opens the **admin** socket by convention, because that is where a backend puts the knobs a
person turns. Doors do not nest, so it is not a superset of anything: the page sees the admin door's
tools and nothing else.

## Two protocols

The daemon builds two ways - MCP `2026-07-28`, or the older `initialize` era - and which one is
installed is decided by `cargo xtask install [--modern]`. `libs/mcp.ts` **probes**, exactly as Claude
Code does: it sends `server/discover`, and falls back to `initialize` on any error. One page therefore
works against either build, and no view above `libs/mcp.ts` knows a protocol exists.
