// The whole page for the imap backend, and the whole file.
//
// `page()` gives the status card and one form per tool on the admin door. The status card lists every
// account with its settings and whether a password is stored, and `add_account` takes the password
// with the rest, so setting an account up is one form. No mail is read here: reading a folder is a
// request to a mail server, and a page that fetched one on load would hang whenever that server was
// slow. `test_account` is where a person asks for that round trip.

import { page } from "../libs/page.ts";

page("imap", "Mail");
