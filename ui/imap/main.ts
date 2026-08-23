// The Mail page: the accounts, and one form per tool on the admin door.
//
// `page()` gives the status card and the forms, each built from its tool's schema. `add_account`
// takes the password with the rest, so adding an account is one form and one call, and
// `update_account` changes one the same way. What a form cannot show is the list of accounts as
// they stand, so the callback below draws that from the status resource and keeps it live.
//
// No mail is read here. Reading a folder is a request to a mail server, and a page that fetched one
// on load would hang whenever that server was slow. `test_account` is where a person asks for that
// round trip.

import { el, fill } from "../libs/dom.ts";
import { page, type Page } from "../libs/page.ts";

const STATUS = "mcp://status";

/** One account as the status resource describes it. Never a password. */
interface Account {
    account: string;
    name: string;
    address: string;
    imap: string;
    /** Whether the keyring holds a password. Absent when the keyring could not be asked. */
    password?: boolean;
    /** Why the keyring could not be asked, when it could not. */
    keyring?: string;
}

page("imap", "Mail", async ({ mcp }: Page) => {
    const list = el("ul", { class: "items" });
    const card = el("section", { class: "card" }, el("h2", {}, "Accounts"), list);

    const draw = async () => {
        const { accounts = [] } = (await mcp.resource(STATUS)) ?? {};
        fill(
            list,
            ...(accounts.length
                ? accounts.map((account: Account) =>
                      el(
                          "li",
                          {},
                          el("span", {}, `${account.name} `, el("span", { class: "muted" }, `${account.address} on ${host(account.imap)}`)),
                          state(account),
                      ),
                  )
                : [el("li", { class: "empty" }, "No account yet. Add one below.")]),
        );
    };
    // A redraw runs on a push from the daemon, so there is nobody to return a rejection to.
    await mcp.watch(STATUS, () => {
        draw().catch((e) => console.error("imap: the accounts stopped redrawing:", e));
    });

    return card;
});

/** One line of fact about the password, without ever having seen it. */
function state(account: Account): HTMLElement {
    if (account.keyring) return el("span", { class: "state bad" }, `The keyring did not answer: ${account.keyring}`);
    if (account.password) return el("span", { class: "state ok" }, "Password stored");
    return el("span", { class: "state warn" }, "No password yet");
}

function host(text: string): string {
    return text.slice(0, text.lastIndexOf(":"));
}
