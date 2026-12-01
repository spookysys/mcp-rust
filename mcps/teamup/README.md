# teamup

Calendars on [Teamup](https://teamup.com) for your agent.

The daemon keeps no copy. Each read is a request to Teamup, and each write goes directly to it.

## What your agent gets

The calendar door, `mcp-teamup.sock`:

| Tool | Use |
|---|---|
| `list_calendars` | List the calendars with their keys and sub-calendars, and the clock and zone of this machine |
| `list_events` | List the events between two moments; a repeating event comes back as its instances |
| `create_event`, `update_event`, `delete_event` | Add, change, and remove an event |

The admin door, `mcp-teamup-admin.sock`, is for you and the Teamup page in Cockpit:

| Tool | Use |
|---|---|
| `set_api_key` | Store the API key in the login keyring |
| `add_calendar`, `remove_calendar` | Add or remove one calendar key |
| `test_connection` | Ask Teamup for the name and sub-calendars of each calendar |
| `offer_tools` | Select which writing and deleting tools an agent gets |
| `forget` | Remove the calendar keys and delete the API key |

## The two keys

Teamup wants two things with each request.

**The API key** tells Teamup which application asks. You need one key for all your calendars.

1. Go to [teamup.com/api-keys](https://teamup.com/api-keys) and request a key. It is free.
2. Give it to `set_api_key`, or type it on the Teamup page in Cockpit. It goes to the keyring.

**A calendar key** tells Teamup which calendar to use and what the holder can do with it. You need
one key for each calendar.

1. Open the calendar on Teamup in a browser. Go to **Settings**, then **Sharing**. Only an
   administrator of the calendar can open the settings.
2. Make a link there, or copy one that exists. The calendar key is the last part of the link. It
   starts with `ks`.
3. Give the key or the whole link to `add_calendar`, or add it on the Teamup page.

If you are not an administrator of the calendar, you cannot make a new link. Use the key from your
own dashboard as an alternative.

The permission of the share link is the permission of your agent. A read-only link gives an agent
that can only read.

The menu names are from the Teamup help pages, checked on 2026-11-30.

## Setup

You configure this server on its **Teamup** page in Cockpit. The
[main README](../../README.md#configuration-through-cockpit) tells you which packages Cockpit needs,
how the pages are installed, and how to open them.

First do the common steps in the [main README](../../README.md#setting-up). Then install this server:

```sh
cargo xtask install teamup
```

Set the API key, add your calendars, and select **Test the connection**. Then register the calendar
door with your agent. The install command prints the line.

## Configuration

| Data | Place |
|---|---|
| Calendar keys | `~/.config/mcp-teamup/setup.json` |
| Switches | `~/.config/mcp-teamup/tools.json` |
| API key | The login keyring, service `mcp-teamup` |

A calendar key is in the settings file and not in the keyring, because each tool call uses it as the
address of the calendar. The settings directory has mode `0700`.

An agent on the calendar door can reach only the calendars that you added. A key that arrives in a
mail does not become usable.

`offer_tools` has two switches. `writing` covers `create_event` and `update_event`, and it starts
at soft consent. Set it to no consent if your agent may write without a question. `deleting` covers
`delete_event`, and it starts at enforced consent, because Teamup has no bin. The
[main README](../../README.md#safety) explains the four positions.

A tool at soft consent or enforced consent tells the agent to get one yes from you first. One yes is
sufficient, because this server sends no invitation and Teamup tells no other person about a change.

`forget` has no switch. It always tells the agent to get a yes, and it is always marked so that
Claude Code asks you before each call.

For a whole-day event, `end` is the last day, included. This is different from the `caldav` server,
which follows iCalendar and ends on the day after.

## Limits

- Each tool needs the network, because there is no local copy.
- `delete_event` has no bin. Teamup removes the event.
- The daemon sends no invitation, and Teamup tells no other person about a change.
