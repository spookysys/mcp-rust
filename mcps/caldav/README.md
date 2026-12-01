# caldav

Appointments and tasks for your agent, on any CalDAV server.

CalDAV is an open standard. Thus this server works with every calendar service that offers it, and
you are not tied to one provider such as Google. The code knows the paths that Nextcloud, Baikal,
Radicale, and sabre/dav use, and it tries the standard `/.well-known/caldav` path first.

The daemon keeps no copy of your calendar. Each read is a request to the server, and each write
goes directly to it. An appointment that you add on your phone is in the next answer.

## What your agent gets

The calendar door, `mcp-caldav.sock`:

| Tool | Use |
|---|---|
| `list_calendars` | List the calendars with their URLs, and the clock and zone of this machine |
| `list_events` | List the appointments between two moments |
| `create_event`, `update_event`, `delete_event` | Add, change, and remove an appointment |
| `list_todos` | List the tasks in a calendar |
| `create_todo`, `update_todo`, `complete_todo`, `delete_todo` | Add, change, finish, and remove a task |

The calendar door also has three prompts: `agenda`, `schedule`, and `conflicts`.

The admin door, `mcp-caldav-admin.sock`, is for you and the Calendar page in Cockpit:

| Tool | Use |
|---|---|
| `set_server`, `set_password` | Set the server address, the user name, and the password |
| `test_connection` | Connect and list what is there |
| `offer_tools` | Select which writing and deleting tools an agent gets |
| `offer_tasks` | Offer the five task tools, or remove them from the calendar door |
| `forget` | Remove the account and delete its password from the keyring |

## Setup

You configure this server on its **Calendar** page in Cockpit. The
[main README](../../README.md#configuration-through-cockpit) tells you which packages Cockpit needs,
how the pages are installed, and how to open them.

First do the common steps in the [main README](../../README.md#setting-up). Then install this server:

```sh
cargo xtask install caldav
```

You need one account on a CalDAV server. No more packages are necessary.

1. Open **Calendar** in Cockpit. Set the server address, such as `https://dav.example.org`, and your
   user name. The bare server address is usually sufficient, because the daemon finds the path.
2. Set the password. Many providers want an app password here, not your login password.
3. Select **Test the connection**.
4. Register the calendar door with your agent. The install command prints the line.

Without Cockpit, an agent on the admin door can call `set_server`, `set_password`, and
`test_connection` for you.

## Configuration

The daemon serves one account, because a person usually has one calendar server.

`offer_tools` has two switches. `writing` covers the tools that add or change an entry, and it
starts at soft consent. Set it to no consent if your agent may write without a question: an entry
in your own calendar reaches nobody. `deleting` covers the
tools that remove an entry, and it starts at enforced consent. The [main README](../../README.md#safety) explains the four positions.

`offer_tasks` is on by default. Set it to off if you keep your tasks in a different place.

A tool at soft consent or enforced consent tells the agent to get one yes from you first. One yes is
sufficient, because this server sends no invitation and tells no other person about a change.

| Data | Place |
|---|---|
| Server address and user name | `~/.config/mcp-caldav/account.json` |
| Switches | `~/.config/mcp-caldav/tools.json` |
| Password | The login keyring, service `mcp-caldav` |

Each time on the wire is your local time with its offset, such as `2026-08-21T16:30:00+02:00`. A
whole-day event uses bare dates. If `/etc/localtime` does not give your zone, set `TZ` in
`~/.config/mcp-caldav/env`.

## Limits

- The daemon signs in with a user name and a password (HTTP Basic). It has no OAuth sign-in.
- Each tool needs the network, because there is no local copy.
- `list_events` shows a repeating event one time, with the start of the series. The daemon does not
  expand it into its occurrences, and it does not show a cancelled occurrence.
- The daemon writes a timed event with the name of its zone and without a `VTIMEZONE` block. Each
  server that we tried accepts that. A strict server could refuse it.
- There are no invitations and no attendees.
- `delete_event` and `delete_todo` have no bin. The server removes the entry.
