// The whole page for the imap backend, and the whole file.
//
// `page()` gives the status card and one form per tool on the admin door. That is every account with
// its settings and whether a password is stored, plus forms for adding an account, changing one,
// setting a password, testing it, editing the spam lists, and the three sweeps.
//
// There is no mail in this page. Reading a folder is a request to a mail server, and a page that
// fetched one on load would hang whenever that server was slow. `test_account` is the deliberate place
// where a person asks for a round trip.

import { page } from "../libs/page.ts";

page("imap", "Mail");
