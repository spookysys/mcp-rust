// The Mail page: the free page, plus the accounts panel this backend draws itself.
//
// The library renders what a backend declares, and it does not know that `add_account` adds one of
// the records the status lists under `accounts`. That knowledge is imap's, so the panel is here: one
// dropdown over the accounts, the add form behind "New account", the edit form behind an existing
// one, and a button for each of the other account tools. `own` tells the library that these four
// tools are drawn here, so they are left out of the generic cards. `open` keeps the consent switches
// in view: which tools an agent gets is a decision a person should see without opening a fold.
//
// No mail is read on this page. Reading a folder is a request to a mail server, and a page that
// fetched one on load would hang whenever that server was slow. `test_account` is where a person
// asks for that round trip.

import { el, fill, label } from "../libs/dom.ts";
import { type Under, toolForm } from "../libs/form.ts";
import { type Page, page } from "../libs/page.ts";
import type { Mcp, Tool } from "../libs/mcp.ts";
import { STATUS } from "../libs/card.ts";

/** The tools that act on one account, and how the panel places each. */
const ADD = "add_account";
const UPDATE = "update_account";
const ON_ONE = ["test_account", "remove_account"];
const OWN = [ADD, UPDATE, ...ON_ONE];
const OFFER = "offer_tools";

page("imap", "Mail", {
    own: OWN,
    open: [OFFER],
    view: ({ mcp, status, tools }: Page) => accounts(mcp, status, tools),
});

/** One account as the status resource describes it. Never a password. */
interface Account {
    account: string;
    name: string;
    [field: string]: unknown;
}

function accounts(mcp: Mcp, status: Record<string, unknown>, tools: Tool[]): HTMLElement {
    const NEW = "";
    const named = (name: string) => tools.find((tool) => tool.name === name);
    const records = () => (status.accounts as Account[] | undefined) ?? [];

    const select = el("select", { class: "picker" });
    const picked = (): Record<string, unknown> =>
        records().find((account) => account.account === select.value) ?? {};
    const options = () => {
        const was = select.value;
        fill(
            select,
            el("option", { value: NEW, selected: was === NEW }, "New account"),
            ...records().map((account) =>
                el(
                    "option",
                    { value: account.account, selected: account.account === was },
                    account.name,
                ),
            ),
        );
    };
    options();

    const answer = el("p", { class: "answer" });
    const under: Under = { key: "account", select, record: picked, answer };

    const add = named(ADD);
    const update = named(UPDATE);
    const adding = add ? toolForm(mcp, add, status, "open", undefined, "Add account") : null;
    const editing = update ? toolForm(mcp, update, status, "open", under, "Save changes") : null;
    const buttons = el(
        "div",
        { class: "actions" },
        ...ON_ONE.map((name) => named(name))
            .filter((tool): tool is Tool => tool !== undefined)
            .map((tool) =>
                toolForm(mcp, tool, status, "button", under, capital(tool.name.split("_")[0])),
            ),
    );

    // With "New account" picked there is no account to act on, so the buttons are greyed out rather
    // than gone: the row keeps its shape, and what they would do stays visible.
    const show = () => {
        const fresh = select.value === NEW;
        if (adding) adding.hidden = !fresh;
        if (editing) editing.hidden = fresh;
        buttons.querySelectorAll("button").forEach((button) => (button.disabled = fresh));
    };
    select.addEventListener("change", show);
    show();

    const panel = el(
        "section",
        { class: "card" },
        el("h2", {}, "Accounts"),
        el("div", { class: "pick" }, select, buttons),
        answer,
        adding,
        editing,
    );

    // An account added or removed shows up in the dropdown on the daemon's push. The picked one
    // stays picked, and a form being edited is left alone. An account that is gone leaves the
    // dropdown on "New account", and the forms follow as if a person had picked that.
    mcp.watch(STATUS, () => {
        mcp.resource(STATUS)
            .then((latest) => {
                status.accounts = latest?.accounts ?? [];
                const was = select.value;
                options();
                if (select.value !== was) select.dispatchEvent(new Event("change"));
            })
            .catch((e) => console.error("imap: the accounts stopped following the daemon:", e));
    }).catch((e) => console.error("imap: the accounts panel could not subscribe:", e));
    return panel;
}

function capital(word: string): string {
    return word.charAt(0).toUpperCase() + label(word.slice(1));
}
