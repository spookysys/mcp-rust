# Open issue

## A read-only agent cannot open a tab of its own

With the `acting` switch at `hidden`, the page door offers the reading tools and `sign_in`, and
nothing else. `tabs` is one of the acting tools, so it leaves the door too.

Evidence: `page_tools` in `src/main.rs` puts every tool in `ACTS` behind `acting`, and `tabs` is in
`ACTS`. The description of `offer_tools` says that `acting` covers the tools that "manage tabs", so
this is the written intent and not an accident. But the page door's instructions tell each agent to
open a tab of its own first, with `tabs`, and `navigate` is behind the same switch.

Impact: a read-only agent can read only the tabs that somebody else opened. It cannot list the tabs
with a tool. When several tabs are open, a call that names no tab is refused, and the refusal lists
the tabs, so the agent can still name one. It can never open or go to a page.

This is a design question, so the code is unchanged. `tabs` does three things: `list` reads,
`open` loads a page as the person, and `close` loses what was typed in a tab. To offer `tabs` to a
read-only agent would let it load any address with the person's cookies.

To resolve this issue, decide what a read-only agent can do:

- only read what a person or a different agent opened (the behaviour now; then change the
  instructions of the page door for that case), or
- also list the tabs (split `list` from `open` and `close`), or
- also open pages (then `navigate` and `tabs` are not acting tools).

Then add a test in `tests/daemon.rs` beside the one that sets `acting` to `hidden`.
