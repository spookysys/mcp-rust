// The Mail page: the free page, plus the accounts panel.
//
// The library draws a panel over a list of records, and does not guess which one. This page says it:
// the accounts the status reports, `add_account` behind "New account", `update_account` behind an
// existing one, and `test_account` and `remove_account` as buttons beside the picker. `own` keeps
// those four out of the generic cards, where they would otherwise appear a second time.
//
// No mail is read on this page. Reading a folder is a request to a mail server, and a page that
// fetched one on load would hang whenever that server was slow. `test_account` is where a person
// asks for that round trip.

import { type Page, page } from "../libs/page.ts";
import { type Records, owned, recordPanel } from "../libs/panel.ts";

const ACCOUNTS: Records = {
    title: "Accounts",
    list: "accounts",
    key: "account",
    add: "add_account",
    update: "update_account",
    actions: ["test_account", "remove_account"],
};

page("imap", "Mail", {
    own: owned(ACCOUNTS),
    view: ({ mcp, status, tools }: Page) => recordPanel(mcp, status, tools, ACCOUNTS),
});
