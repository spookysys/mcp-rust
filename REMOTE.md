# A remote bridge for these daemons

This is a design, not a program. It describes a layer that lets an agent on another machine reach the
daemons here over the internet, and it says what that layer must not become. No code for it exists
in this repository.

Do not confuse it with the `mcp-remote` crate, which exists and works. `mcp-remote` goes the other
way: it connects an agent on this machine to an MCP server on another machine. The
[README](README.md#mcp-remote) describes it. The bridge in this file is called `bridged` below.

## What it is for

Today an agent reaches a daemon through `ncat -U` on the same machine. The daemon's socket is in
`$XDG_RUNTIME_DIR`, which only this user can open. That is the whole access control, and it is enough
while the agent runs here.

The bridge carries the same messages over the network. It listens for MCP over HTTPS, opens the local
Unix socket a request is for, and relays the newline-delimited JSON-RPC between them. It reads the
messages only as far as it must to know which door a request belongs to. It does not answer a request
itself, change a message, or keep a copy.

It also serves the admin surface: the same pages Cockpit shows, and the same admin doors, so a person
on a laptop can configure a daemon on a home server without Cockpit on that server.

## Non-goals

**One user.** The bridge serves one person: the user it runs as. It has one credential, and every door
behind it belongs to that one person. It is not a cloud service, and it must not grow into one.

This is a design choice, not a missing feature. A daemon keeps its secrets in the login keyring, under
`service=mcp-<backend>` and `account=<id>`, and it has no notion of two users: one process, one keyring,
one set of settings. To serve many users a service would have to hold each user's secrets itself,
separate them, and hand each daemon the right ones. That is a second design, with its own rules for
credentials, and it would reach into every backend. We keep the daemon simple and put the boundary at
the network edge instead. A household with two people runs two daemons and two bridges, one per account.

Other non-goals:

- It is not a protocol translator between the two MCP eras. Each daemon already serves one era; the
  bridge relays whatever that daemon speaks.
- It stores nothing. No message log, no session database, no cache.
- It does not multiplex doors into one connection. Each door stays its own MCP, as it is locally.

## Shape

```
remote agent ----> HTTPS ----> bridged ----------------------> mcp-imap.sock ------> imapd
   (MCP over                   (one per user,                  mcp-imap-admin.sock
    Streamable HTTP)            systemd --user)                mcp-caldav.sock
                                                               mcp-teamup.sock
                                                               ...
browser --------> HTTPS ----> bridged ------> the admin doors, and the Cockpit pages
   (the admin pages)                          served from $XDG_DATA_HOME/cockpit/
```

`bridged` runs as the same user as the daemons, because only that user can open `$XDG_RUNTIME_DIR`.
It is a `systemd --user` service like the rest, and it is the only piece that listens on a network.

## The doors it exposes

The daemons follow one naming rule: `$XDG_RUNTIME_DIR/mcp-<backend>.sock` is the bare door, and
`mcp-<backend>-<door>.sock` is a named one. The bridge reads that directory, so a backend added later
appears without a change here. It never recovers a name by guessing; it uses the same rule the units
are written from.

Each door becomes one endpoint:

| local | remote |
|---|---|
| `mcp-imap.sock` | `POST /mcp/imap` |
| `mcp-imap-admin.sock` | `POST /mcp/imap/admin` |
| `mcp-teamup.sock` | `POST /mcp/teamup` |
| any door not installed | `404`, naming the backend |

A door is not a boundary, as it is not locally: the token decides who may connect, and one person
holds it. The admin endpoints are still worth keeping apart, because a client's tool list should stay
short and an agent should not be offered the settings tools by accident. The bridge can leave the admin
endpoints off by a setting, and that is the default for an agent-facing deployment.

## The transport on the wire

The bridge presents Streamable HTTP, the standard HTTP transport of MCP:

- A client `POST`s one JSON-RPC message to the door's endpoint. The bridge writes it as one line to the
  socket and reads the reply line, which it returns as the HTTP response.
- A reply that comes with notifications (a subscription, a log record, progress) is streamed on that
  response as Server-Sent Events.

How the bridge connects a client to a socket depends on the protocol that the daemon behind the
door was built for. We checked the two cases against the official MCP changelog on 2026-11-30.

- **MCP `2026-07-28`** (the `--modern` build) has no `initialize` handshake, no `Mcp-Session-Id`
  header, and no session in the protocol. Each request names its own version. The bridge mints
  nothing: it opens a socket for a request, and keeps it open while the response streams.
- **The `initialize` era** (the default build, `2025-11-25`) has sessions. The bridge mints a
  `Mcp-Session-Id` on the `initialize` request and maps it to one open socket, so the daemon's
  notifications reach the right client. A client can open the endpoint with `GET` to receive them.
  The session lives only in the bridge, and losing it costs a reconnect.

The older HTTP transport with a separate SSE endpoint is deprecated in `2026-07-28`, so the bridge
does not serve it. The details of this section are a design and are not tested against a client.

A daemon can stop, and systemd starts it again on the next connection. The bridge treats a socket
that will not open as that: it opens a fresh connection, which activates the daemon, and retries once.
A door whose backend is not installed answers `503`, naming the backend, rather than hanging.

## Authentication

One secret, because there is one user. The bridge stores a token in the keyring, under
`service=mcp-bridge` and `account=token`, and every request must present it as
`Authorization: Bearer <token>`. The check compares the whole token in constant time. There are no
accounts, no sessions to log in to, no OAuth, and nothing to reset by email.

The token is minted on the admin page (or by an admin tool) and shown once. Rotating it is one button;
the old token stops working at once.

Where TLS comes from is a separate decision, and the bridge should not force one:

- **A tunnel is the simplest exposure, and the recommended one.** WireGuard, Tailscale, or an SSH port
  forward puts the client on a private network with the host, and the bridge listens on the tunnel
  address or on loopback. There is no public port and no certificate to renew. For one person this is
  the least code and the least risk.
- **A reverse proxy** (Caddy, nginx) terminates TLS and forwards to the bridge on `127.0.0.1`. The
  bridge then speaks plain HTTP on loopback and does no certificate work. This is the choice when the
  agent cannot join a tunnel.
- **The bridge terminates TLS itself** with `rustls`, using a certificate the person provides. This is
  the most self-contained and the most work: certificate issuance and renewal are then ours to run.
  ACME is out of scope for the first version.

The bridge refuses to serve plain HTTP on a non-loopback address unless the person says so on purpose,
so a mistake cannot publish an unauthenticated port by accident.

## The admin surface

The Cockpit pages are plain HTML and JavaScript, and all of their contact with a daemon lives in
`ui/libs/transport.ts`. That is the one place to change: a transport that speaks the bridge's endpoint
instead of a Unix socket gives the same pages over the network, with no page code changed and no second
copy of the UI.

So the bridge serves:

- the built pages from `$XDG_DATA_HOME/cockpit/<backend>/`, at `/<backend>/`, and
- their MCP calls, at the backend's admin endpoint.

A person then opens `https://host/` and configures a daemon exactly as they would in Cockpit: add a
mail account, set a Teamup API key, choose which tools an agent gets. The pages are the same files
Cockpit serves; the bridge is a second front door to them, not a second UI.

Cockpit itself stays the better tool on the machine that has it. The bridge's admin surface exists for
the machine that does not, and for a person who is not sitting at it.

## What it reuses, and what it needs

- The door naming rule, so it lists what is installed without a config file.
- `net::tls` for TLS, when the bridge terminates it, and `net::http` for the parts of HTTP it can share.
- `mcp::secret` for the token, so the keyring is the one place a secret lives, as everywhere else.
- The built Cockpit pages, unchanged.

One piece does not exist yet: `net` has an HTTP **client** and no **server**. The bridge needs a small
HTTP/1.1 server on a TLS stream. It is a few hundred lines and brings no dependency, which is the same
trade `net::http` already makes on the client side. It is the first thing to build.

## Failure and edges

- **The daemon is not installed.** The endpoint answers `503` and names the backend, so the client can
  say which server is missing rather than reporting a dead connection.
- **The daemon stops between requests.** The next request opens the socket again; systemd starts the
  daemon. Nothing is lost, because nothing was held.
- **The socket drops mid-subscription.** The bridge ends the SSE stream. The client reconnects, and the
  subscription is re-opened by the client, as it would be against any server.
- **The token is wrong or missing.** `401`, with no detail beyond that, and no door is opened. The
  socket is never touched on a refused request.
- **A request is cancelled.** `notifications/cancelled` is relayed like any other message, so the
  daemon stops speaking for that request, exactly as it does locally.
- **Two clients, one door.** Each gets its own socket and its own session. That is what a local
  connection already is, and the daemon serves several.

## What must stay true

- **The bridge is not a daemon of its own kind.** It adds no tool, no resource, no prompt, and no
  notion of "admin". It moves bytes between a socket and a network connection, and the doors keep
  meaning what they mean locally.
- **It never reads a secret.** It does not open the keyring of a backend, and it never sees a password
  an agent sends. Its own token is the only secret it holds.
- **It stays one user.** The moment it needs per-user secrets, accounts, or isolation, it has become a
  different design, and that design is not this one.
- **No public port by default.** Loopback, or a tunnel, unless the person chooses otherwise and says so
  where it can be seen.
