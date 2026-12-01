# imap

Mail for your agent, on any IMAP server.

IMAP and SMTP are open standards. Thus this server works with every provider that offers them, and
you are not tied to one provider such as Gmail. You can move your mail to a different provider, and
your agent keeps the same tools.

The daemon keeps no copy of your mail. A search is a `SEARCH` on the server, and a read is a
`FETCH`. Each answer shows the mailbox as it is at that moment.

## What your agent gets

The mail door, `mcp-imap.sock`:

| Tool | Use |
|---|---|
| `list_accounts` | List the accounts, and the clock and zone of this machine |
| `list_folders` | List the folders with their roles, such as `\Sent` and `\Trash` |
| `folder_status`, `unread_count` | Count the messages and the unread messages |
| `search`, `latest` | Find messages; the answer has headers only |
| `read` | Read one message as Markdown; this does not mark it as read |
| `save_attachment` | Write an attachment to disk and return the path |
| `find_thread`, `find_by_message_id` | Follow a conversation across folders |
| `flags`, `move`, `delete`, `create_folder` | File the mail |
| `save_draft` | Put a draft in the Drafts folder; this sends nothing |
| `send`, `reply`, `forward` | Send mail through SMTP |
| `check_spam`, `domain_stats` | Report why a message looks like spam, and who sends the most mail |

The mail door also has three prompts: `triage`, `draft_reply`, and `waiting_on`.

The admin door, `mcp-imap-admin.sock`, is for you and the Mail page in Cockpit:

| Tool | Use |
|---|---|
| `add_account`, `update_account`, `remove_account`, `test_account`, `list_accounts` | Manage the accounts |
| `offer_tools` | Select which sending, filing, and deleting tools an agent gets |
| `spam_lists`, `edit_spam_list` | Keep your own lists of spam domains and allowed domains |
| `delete_spam`, `delete_by_domain`, `delete_by_search` | Delete in bulk, after a preview |

## Setup

You configure this server on its **Mail** page in Cockpit. The
[main README](../../README.md#configuration-through-cockpit) tells you which packages Cockpit needs,
how the pages are installed, and how to open them.

First do the common steps in the [main README](../../README.md#setting-up). Then install this server:

```sh
cargo xtask install imap
```

You need a mail account with IMAP access and SMTP access. No more packages are necessary.

1. Open **Mail** in Cockpit and add an account. Give it a name, the IMAP server, your user name, and
   the password. Many providers want an application password here, not your login password.
2. Select **Test**. `test_account` signs in and reports what it finds.
3. Register the mail door with your agent. The install command prints the line.

Without Cockpit, an agent on the admin door can call `add_account` and `test_account` for you.

## Configuration

| Setting | Default |
|---|---|
| IMAP port | 993, TLS from the first byte. Port 143 upgrades with STARTTLS. |
| SMTP server | The daemon guesses it from the IMAP server. Set `smtp_host` if the guess is wrong. |
| SMTP port | 587 with STARTTLS. Port 465 is TLS from the first byte. |
| `smtp_user`, `smtp_password` | The IMAP user name and password |
| `save_to_sent` | On: the daemon files a copy of each sent message |
| `sent_folder` | The folder that the server marks as `\Sent` |
| `bcc` | Empty. These addresses get a copy of each message that the account sends. |

The **Active consent** card has three switches: sending (`send`, `reply`, `forward`), filing
(`move`), and deleting (`delete`). Each switch is disabled, no consent, soft consent, or enforced
consent. The [main README](../../README.md#safety) explains the four positions. Sending and
deleting start at enforced consent. Filing starts at soft consent.

The daemon keeps its files in these places:

| Data | Place |
|---|---|
| Accounts | `~/.config/mcp-imap/accounts.json` |
| Your spam and allow lists | `~/.config/mcp-imap/domains.json` |
| Consent switches | `~/.config/mcp-imap/tools.json` |
| Passwords | The login keyring, service `mcp-imap` |
| Saved attachments | `~/Downloads/mail`, unless the agent names a different directory |

## Consent

Sent mail cannot be recalled. Thus `send`, `reply`, and `forward` tell the agent to show you the
final message first: the exact text, the recipients, and the attachments. The agent sends only after
your yes to that message. One yes is sufficient. The agent also shows you a message that you
dictated, because dictation can change words. You can tell the agent to send without showing, for
example "send it without showing it to me". The agent then keeps to the scope that you named and
reports what it sent. `save_draft` sends nothing, so the agent can show you a draft while you agree
on the text. With the sending switch at no consent, the tools do not tell the agent to ask.

A bulk delete on the admin door shows what it would delete. It deletes nothing until you call it
again with `preview: false`. `delete` moves messages to the trash when the server has a trash folder.

## Limits

- The daemon signs in with a user name and a password. It has no OAuth sign-in, so a provider that
  accepts only OAuth for IMAP does not work.
- Each tool needs the network, because there is no local copy.
- The password never goes over a connection without TLS. If a server on port 143 or 587 offers no
  STARTTLS, the daemon refuses to sign in.
- The spam check gives reasons, not a decision. Read the reasons before you let a bulk delete use
  them.
- Tools on the same account run one after the other, because one IMAP connection has one selected
  folder.
