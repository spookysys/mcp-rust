# gdrive

Files on Google Drive and cells in a Google spreadsheet for your agent.

Know this first: you must sign in to Google again each week. Google stops accepting the token of
a private OAuth client seven days after the sign-in, and it does not renew one silently. The
sign-in is one button and one yes. See [The weekly sign-in](#the-weekly-sign-in).

The daemon keeps no copy. Each read is a request to Google. It speaks the Drive v3 API and the
Sheets v4 API directly, as JSON over HTTPS, with no Google client library.

## What your agent gets

The drive door, `mcp-gdrive.sock`:

| Tool | Use | Default |
|---|---|---|
| `search_files` | Find files by name and by the text in them | Always offered |
| `read_file` | Read a file as text: a Doc as Markdown, a Sheet as CSV, slides as plain text | Always offered |
| `read_sheet` | Read the cells of one sheet as rows | Always offered |
| `download_file` | Copy a file to this machine and return the path | Soft consent |
| `upload_file` | Copy a file from this machine to Drive | Soft consent |
| `update_cell` | Write one cell of a spreadsheet | Enforced consent |
| `create_folder`, `rename_file`, `move_file` | Organise files | Soft consent |
| `trash_file`, `restore_file` | Put a file in the bin of Drive, and take it back | Enforced consent |
| `authorise` | Start the sign-in with Google again | Always offered |

The admin door, `mcp-gdrive-admin.sock`, is for you and the Drive/Google page in Cockpit:

| Tool | Use |
|---|---|
| `set_client` | Store the id and the secret of your OAuth client |
| `authorise` | Start the sign-in with Google |
| `test_connection` | Ask Google which account the daemon is signed in as |
| `offer_tools` | Change the defaults in the table above |
| `forget` | Remove the account and the OAuth client, and delete the two secrets |

## Setup

You configure this server on its **Drive/Google** page in Cockpit. The
[main README](../../README.md#configuration-through-cockpit) tells you which packages Cockpit needs,
how the pages are installed, and how to open them.

First do the common steps in the [main README](../../README.md#setting-up). Then install this server:

```sh
cargo xtask install gdrive
```

Google does not let a program read your Drive with a password. You must make an OAuth client that
identifies this daemon to Google. You do this one time. Then you authorise the daemon for your
account, and you do that again each week (see [The weekly sign-in](#the-weekly-sign-in)).

### Step 1: make an OAuth client in the Google Cloud console

The code needs these things from Google:

- An OAuth client of the type **Desktop app**. The Drive/Google page in Cockpit links to
  [the page that makes one](https://console.cloud.google.com/apis/credentials/oauthclient).
  The type must be Desktop app. Google lets such a client use any loopback port, so you configure no
  redirect address.
- Permission for two scopes: `https://www.googleapis.com/auth/drive` and
  `https://www.googleapis.com/auth/spreadsheets`. The daemon asks for full Drive access and not for
  read-only access, because the tools that move, rename, or bin a file need it.
- Access to the Drive API and the Sheets API, because those are the two APIs that the daemon calls.

In the [Google Cloud console](https://console.cloud.google.com), sign in with a Google account
and make these things, in a project of your own:

1. A project, if you do not have one.
2. The Google Drive API and the Google Sheets API, enabled for that project.
3. The OAuth consent screen (Google calls this area the Google Auth platform). Set the audience to
   external, leave the app in testing, and add your own Google account as a test user. Google lets
   only the listed test users sign in to an app in testing.
4. An OAuth client of the type Desktop app. Copy its client id and its client secret.

The names of the pages in the console change. What must exist at the end does not: the two APIs
enabled, the consent screen in testing with your account as a test user, and a Desktop app client.
Checked against the Google documentation on 2026-11-30.

### Step 2: give the client to the daemon

Open **Drive/Google** in Cockpit and put in the client id and the client secret. The client id ends
in `.apps.googleusercontent.com`. The secret goes to the login keyring. The page shows the id, so
you can check what you pasted.

Without Cockpit, an agent on the admin door can call `set_client` for you.

### Step 3: say yes to Google

1. Select **Say yes to Google** on the page. The daemon opens a port on the loopback interface and
   answers with an address at Google.
2. The page opens that address in a new tab. Select your account and say yes.
3. Google sends your browser back to the loopback port. The daemon takes the code, gets the token,
   and stores it in the keyring. You copy nothing.
4. Select **Test the connection**.

The port is open on `127.0.0.1` only, for one request, for a maximum of five minutes. The kernel
selects the port number. The browser must run on the same machine as the daemon, because Google
sends it to `127.0.0.1`.

Then register the drive door with your agent. The install command prints the line.

### The weekly sign-in

Google stops accepting the token seven days after the sign-in. The Google documentation says that
an external app in testing gets refresh tokens that expire after seven days. To leave testing, an
app with the Drive scopes needs a verification by Google. We tried a silent renewal, and Google
refused it.

When the token expires, each drive tool fails with a message that says so. Then the agent calls
`authorise` and opens the address, or you select **Authorise again** on the page. You say yes at
Google, and the daemon stores the new token.

## Configuration

`offer_tools` has five switches: `writing`, `organising`, `trashing`, `downloading`, and
`uploading`. The table at the top shows where each one starts. The [main README](../../README.md#safety) explains the four positions.

A tool at soft consent or enforced consent tells the agent to get one yes from you first. One yes is
sufficient, because this server cannot share a file, invite a person, or send anything.

| Data | Place |
|---|---|
| Client id | `~/.config/mcp-gdrive/account.json` |
| Switches | `~/.config/mcp-gdrive/tools.json` |
| Client secret and refresh token | The login keyring, service `mcp-gdrive` |
| Downloaded files | `~/Downloads/drive`, unless the agent names a different directory |

No tool returns a secret. An agent on the drive door cannot read or replace the OAuth client, and it
cannot remove the account.

## Limits

- You must sign in again each week.
- `upload_file` refuses a file that is larger than 5 MB.
- `update_cell` writes one cell. The daemon cannot get the old value back.
- There is no tool that deletes a file for good. `trash_file` puts it in the bin, where Google keeps
  it for thirty days.
- `download_file` never writes over a file. A second copy gets a number.
- `read_file` refuses a file that has no text form, such as a photograph. Use `download_file`.
- Each tool needs the network, because there is no local copy.
- The daemon serves one Google account.
