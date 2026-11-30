# A client can drop tools from a door, silently

Status: open, to investigate. Measured 2026-10-15 on OpenCode 2.0.29, one machine,
one agent session.

At that time this server was named `browser`. The client output that this note quotes keeps that
name.

This note records a client behaviour that costs a door most of its page tools. It
is written down because nothing in this daemon is at fault, and because the next
person to see "the tools are missing" will otherwise look here first.

## What was seen

The client reports, on every connection, the number of tools the daemon declared:

| server | declared by the daemon | in the agent's catalogue |
|---|---|---|
| bowser | 23 | 15 |
| pixellab | 104 | 102 |
| rea | 207 | 207 |
| spritecook | 44 | 44 |
| imap | 20 | 20 |
| gdrive | 11 | 11 |
| caldav | 10 | 10 |
| teamup | 5 | 5 |

The eight tools the bowser door loses:

    snapshot  find  screenshot  navigate  click  hover  fill_form  evaluate

The fifteen it keeps:

    apps  console_messages  handle_dialog  navigate_back  network_requests
    press_key  remove_app  resize  select_option  set_app  sign_in  tabs  type
    upload  wait_for

A call to a missing one comes back from the client, before any request reaches the
daemon:

    Unknown tool 'browser.snapshot'. Did you mean tools.browser.select_option?

So the tool is absent from the catalogue the agent is handed. It is not refused at
call time, and the daemon never sees the request.

Setting `codemode: false` on that one server made the agent see none of its tools at
all, while the connection log still reported 23. Setting it back restored 15, not 23.
So neither position of that switch reaches the missing eight through this client.

## What it is not

- **Not the daemon.** It declares 23, and the client's own log records that count
  arriving. The door answers the same list to any caller.
- **Not the consent switches.** They stood at `acting: soft`, `scripting: soft`.
  `soft` offers the tools and leaves the asking to each description; only `hidden`
  takes a tool away, and a hidden tool is removed by the daemon, which answers
  `no such tool` in the daemon's words. The answer here was the client's, and its
  wording differs.
- **Not the transport.** The second case, pixellab, is a remote HTTP server with an
  API key and no consent switches at all.
- **Not the `ask_first!` macro.** Four tools declared with it survive
  (`navigate_back`, `type`, `upload`, `press_key`), and three of the missing eight
  are plain reads that do not use it (`snapshot`, `find`, `screenshot`).
- **Not a per-server cap.** `rea` keeps all 207 and `spritecook` all 44, while the
  bowser drops 8 of 23 and pixellab 2 of 104. No numeric ceiling fits those.
- **Not output size or writing to disk.** `console_messages` and
  `network_requests` return large answers and survive; `click` and `hover` return
  almost nothing and vanish.

## Where the loss happens

In the client, between receiving a server's tool list and building the catalogue
the agent may call. Its own executable carries that builder. The relevant path walks
the server's tools, tests each against a filter, and does a bare `continue` before
adding it to a map; the native list and the Code Mode list are both built from that
same map afterwards. One predicate therefore governs both modes.

The same executable carries an explicit reservation for the name `execute`, which
is refused for any server that is not in Code Mode. That proves a name-and-
permission-shaped check lives there. The exact predicate could not be read out of a
minified bundle, and the client's source was not found in the time we had. The call site
was found on 2026-10-17; the last section says what it does.

## Hypotheses, strongest first

1. **An input schema the catalogue builder cannot convert.** A tool whose schema
   uses a construct the builder rejects is dropped without a message. This fits both
   cases, and the eight missing bowser tools are exactly the ones with the richer
   inputs: element handles, a key-value map, an options object, arbitrary script.
2. **A name or policy blocklist in the client.** The reservation for `execute`
   shows the client does refuse names. A broader list, or a rule keyed on an
   annotation, would produce the same split.
3. **A list the client applies silently.** This daemon recomputes which tools a door
   serves and tells its clients when that answer moves. The number in the log is the
   connect-time count. If a later update is applied without a new count, a door could
   show 23 while the agent holds 15. Pixellab would then need a second cause, so this
   ranks below the first two.
4. **A collision on the sandbox object.** A tool name that matches a method on the
   object the client builds per server could be shadowed rather than listed.

## Why it matters

The eight that vanish are the reading and the clicking half of the page door: what
the page says, and what it means to act on the page. `type` and `press_key` survive
without a way to read the page they act on, and `tabs` survives without `navigate`.
A door whose page tools cannot be reached is a door an agent cannot drive.

## What to do next, cheapest first

1. Identify the two pixellab tools that vanish, by comparing the client's catalogue
   with that server's own list. Two independent cases are worth more than one.
2. Compare the raw declarations of the eight dropped tools with the fifteen kept
   ones: input schema, annotations, description. Take them from this source tree
   (`mcps/bowser/src/main.rs`), never by sending a request to a running daemon by
   another route.
3. Search the client's binary or source for the filter predicate, starting from the
   strings `reserved for CodeMode`, `Unknown tool namespace`, and `Skipping invalid`.
4. Test the dynamic-list idea: call a surviving tool, then re-read the catalogue.
5. Then decide: if the cause is the schema shape, declare the schemas so no client
   has to guess. If the cause is in the client, report it upstream with the two
   counts and the eight names in hand.

## Reproduce

1. Register the bowser door with a client that offers Code Mode, and leave
   `codemode` at its default.
2. Note the tool count in the client's log for that server, then the tools the agent
   can actually call.
3. Call one of the missing eight from the agent's sandbox and read the client's
   answer: it names the tool as unknown, which the daemon never does for a tool it
   serves.

## Open

- Whether other clients drop the same eight. Only one client was measured.
- Whether the drop is stable across restarts, versions, and servers with similar
  counts.
- Whether the answer moves when the daemon's own switches change, which would tell
  hypothesis 3 from the rest.

## Seen again, 2026-10-17

A second OpenCode session on this machine holds the same fifteen tools and is missing the
same eight. The check asked the client's own Code Mode catalogue by name, so it reached no
daemon and cost no browser action:

    search({ query: "<name>", namespace: "browser" })

Each of the eight gave nothing back. Each kept name tried as a control (`tabs`, `type`,
`press_key`, `console_messages`, `wait_for`, `apps`, `sign_in`) answered.

The same catalogue reports this server with 15 tools and `pixellab` 105, where this note measured
102 of 104 for pixellab. The bowser count is the one that matches; the pixellab number may
have moved for its own reasons, or with its version.

## What the client does with a definition it refuses, 2026-10-17

The client's executable carries the registry that holds every tool. Its `add` runs a
validation on each registration; a failure is pushed onto an error list and the tool is not
added. A later notification pass logs those entries as `Skipping invalid tool registration`
and discards them, so nothing reaches the person or the log.

The validation that fails here builds a schema over
`{type, name, description, inputSchema, outputSchema?}`, taken from the tool's own wire
fields. Its catch makes the message `Invalid tool definition <name>: <reason>`, and that
message is then thrown away with the rest. So the reason exists, in a form the client
discards. A second path in the same function refuses the name `execute` for a server outside
Code Mode.

Two causes are now ruled out. The name checks pass: every bowser tool name is a plain
`[A-Za-z0-9_-]+` word, and this backend sends no `outputSchema` at all. What remains is the
input schema conversion, and the exact field it refuses is not yet known.

The same client log shows `permission=browser_snapshot` being evaluated on 2026-10-10, so
the tool was still in the catalogue then. The drop arrived with the version this note
measured.
