// The Mail page: the accounts, and the spam lists folded away under them.
//
// Everything a person sees here is written for a person. The tools' descriptions and schemas are
// written for a model and are not shown; the form below names its own fields. One form adds an
// account in one step, which is three calls in a row: `add_account`, `set_password`, and
// `test_account`. The same form changes an account, prefilled from what the daemon reports.
//
// The sweeps that delete in bulk are not on this page. They are for an agent on the admin door,
// which shows the person the preview and asks. The spam lists are here because nothing else offers
// a person a way to edit them.
//
// No mail is read here. Reading a folder is a request to a mail server, and a page that fetched one
// on load would hang whenever that server was slow. "Test" is where a person asks for that round trip.

import { el, fill, shell } from "../libs/dom.ts";
import { Mcp } from "../libs/mcp.ts";
import { openDoor } from "../libs/transport.ts";

const STATUS = "mcp://status";

/** One account as the status resource describes it. Never a password. */
interface Account {
    account: string;
    name: string;
    address: string;
    user: string;
    imap: string;
    smtp: string;
    save_to_sent: boolean;
    bcc: string[];
    sent_folder?: string;
    smtp_user?: string;
    /** Whether the keyring holds a password. Absent when the keyring could not be asked. */
    password?: boolean;
    /** Why the keyring could not be asked, when it could not. */
    keyring?: string;
}

/** A field of the account form: what a person sees, and the argument it becomes. */
interface Field {
    key: string;
    label: string;
    hint?: string;
    type?: "text" | "password" | "number" | "checkbox";
    required?: boolean;
    /** Under "More settings". */
    more?: boolean;
    /** Only `update_account` takes it, so it is offered only when changing an account. */
    editOnly?: boolean;
    /**
     * When changing an account, an empty box means "none" and is sent as such, because the box was
     * filled from the account and emptying it is a choice. Otherwise an empty box is left out.
     */
    clears?: boolean;
}

const FIELDS: Field[] = [
    { key: "name", label: "Name", hint: "Work, Private, or the address itself.", required: true },
    { key: "host", label: "Mail server", hint: "The IMAP server, such as imap.example.org.", required: true },
    { key: "user", label: "User name", hint: "What the server knows you by. Often the full address.", required: true },
    {
        key: "password",
        label: "Password",
        type: "password",
        hint: "Goes into the login keyring and is never shown again. Many providers want an app password here.",
    },
    { key: "address", label: "Send from", hint: "Only if it differs from the user name.", more: true },
    { key: "port", label: "IMAP port", type: "number", hint: "993 is TLS. 143 upgrades with STARTTLS.", more: true },
    { key: "smtp_host", label: "SMTP server", hint: "Guessed from the mail server when empty.", more: true },
    { key: "smtp_port", label: "SMTP port", type: "number", hint: "587 is STARTTLS. 465 is TLS from the start.", more: true },
    {
        key: "smtp_user",
        label: "SMTP user name",
        hint: "Only if the provider wants a different one for sending.",
        more: true,
        clears: true,
    },
    {
        key: "smtp_password",
        label: "SMTP password",
        type: "password",
        hint: "Only if the provider wants a different one for sending.",
        more: true,
    },
    {
        key: "sent_folder",
        label: "Sent folder",
        hint: "Only when the server has no Sent folder of its own.",
        more: true,
        editOnly: true,
        clears: true,
    },
    {
        key: "bcc",
        label: "Quiet copies",
        hint: "Addresses copied on everything sent, separated by commas.",
        more: true,
        editOnly: true,
        clears: true,
    },
    { key: "save_to_sent", label: "Keep a copy of sent mail", type: "checkbox", more: true, editOnly: true },
];

async function main(): Promise<void> {
    const { main, fail } = shell("Mail");
    try {
        const mcp = await Mcp.open(await openDoor("imap"));

        const adding = el("div");
        const add = el("button", {
            class: "primary",
            onclick: () => {
                if (adding.childElementCount) return;
                fill(adding, el("section", { class: "card" }, ...accountForm(mcp, undefined, () => fill(adding))));
                adding.querySelector("input")?.focus();
            },
        }, "Add account");
        const accounts = el("div");
        main.append(el("div", { class: "head" }, el("h1", {}, "Mail accounts"), add), adding, accounts);

        const draw = async () => {
            const status = await mcp.resource(STATUS);
            const list: Account[] = status.accounts ?? [];
            fill(
                accounts,
                status.problem ? el("p", { class: "answer failed" }, String(status.problem)) : null,
                ...(list.length
                    ? list.map((account) => accountCard(mcp, account))
                    : [el("p", { class: "empty" }, "No account yet.")]),
            );
        };
        // A redraw runs on a push from the daemon, so there is nobody to return a rejection to.
        await mcp.watch(STATUS, () => {
            draw().catch((e) => console.error("imap: the accounts stopped redrawing:", e));
        });

        main.append(spamLists(mcp));
    } catch (e) {
        fail(e);
    }
}

// ---- one account ----------------------------------------------------------------------------------

function accountCard(mcp: Mcp, account: Account): HTMLElement {
    const card = el("section", { class: "card" });
    const body = () => {
        const answer = el("p", { class: "answer" });
        const actions = el("div", { class: "actions" });

        const test = el("button", {
            onclick: () => {
                say(answer, `Signing in to ${host(account.imap)}...`);
                testAccount(mcp, account.account)
                    .then((summary) => say(answer, summary, "ok"))
                    .catch((e) => say(answer, String(e), "failed"));
            },
        }, "Test");
        const edit = el("button", { onclick: () => fill(card, ...accountForm(mcp, account, body)) }, "Edit");

        // No `confirm()`: Cockpit's frame sandbox has no `allow-modals`, so the browser would answer
        // "no" without asking. The question is put in the card instead.
        const plain = () => fill(actions, test, edit, remove);
        const remove = el("button", {
            class: "link",
            onclick: () =>
                fill(
                    actions,
                    el("span", {}, `Forget "${account.name}" and its password? The mail on the server stays.`),
                    el("button", {
                        class: "danger",
                        onclick: () => {
                            mcp.call("remove_account", { account: account.account })
                                .then(({ text, failed }) => failed && say(answer, text, "failed"))
                                .catch((e) => say(answer, String(e), "failed"));
                        },
                    }, "Remove"),
                    el("button", { class: "link", onclick: plain }, "Keep"),
                ),
        }, "Remove");
        plain();

        const state = account.keyring
            ? el("p", { class: "state bad" }, `The keyring did not answer: ${account.keyring}`)
            : account.password
              ? el("p", { class: "state ok" }, "Password stored")
              : el("p", { class: "state warn" }, "No password yet");

        fill(
            card,
            el("h3", {}, account.name),
            el("p", { class: "sub" }, `${account.address} on ${host(account.imap)}`),
            state,
            actions,
            answer,
        );
    };
    body();
    return card;
}

/**
 * The form that adds an account, or changes `account` when one is given, as the contents of a card.
 * `close` takes it away.
 */
function accountForm(mcp: Mcp, account: Account | undefined, close: () => void): HTMLElement[] {
    const answer = el("p", { class: "answer" });
    const preset = account ? values(account) : {};
    const fields = FIELDS.filter((field) => account || !field.editOnly);
    const control = (field: Field): HTMLElement => {
        const initial = preset[field.key];
        if (field.type === "checkbox") {
            return el(
                "label",
                { class: "check" },
                el("input", { name: field.key, type: "checkbox", checked: initial === true }),
                el("span", {}, field.label),
            );
        }
        const hint =
            field.type === "password" && account
                ? "Leave empty to keep the stored one."
                : field.hint;
        return el(
            "label",
            { class: "field" },
            el("span", {}, field.label, field.required ? el("em", { class: "required" }, " *") : null),
            el("input", {
                name: field.key,
                type: field.type ?? "text",
                required: field.required === true && !account,
                value: initial == null ? "" : String(initial),
                autocomplete: field.type === "password" ? "new-password" : "off",
            }),
            hint ? el("p", { class: "hint" }, hint) : null,
        );
    };

    const submit = el("button", { type: "submit", class: "primary" }, account ? "Save" : "Add account");
    const cancel = el("button", { type: "button", class: "link", onclick: close }, "Cancel");
    const form = el(
        "form",
        {
            onsubmit: (event: Event) => {
                event.preventDefault();
                submit.setAttribute("disabled", "");
                save(mcp, account, form, fields, (text, how) => say(answer, text, how))
                    .then(() => fill(cancel, "Close"))
                    .catch((e) => say(answer, String(e), "failed"))
                    .finally(() => submit.removeAttribute("disabled"));
            },
        },
        ...fields.filter((field) => !field.more).map(control),
        el(
            "details",
            { class: "more" },
            el("summary", {}, "More settings"),
            ...fields.filter((field) => field.more).map(control),
        ),
        el("div", { class: "actions" }, submit, cancel),
        answer,
    );
    return [el("h3", {}, account ? `Change ${account.name}` : "Add an account"), form];
}

/**
 * Save the form: add or change the account, store a password if one was typed, then sign in. Each
 * step reports before it starts, so a slow one says what it is waiting for.
 */
async function save(
    mcp: Mcp,
    account: Account | undefined,
    form: HTMLFormElement,
    fields: Field[],
    report: (text: string, how?: "ok" | "failed") => void,
): Promise<void> {
    const args: Record<string, unknown> = {};
    const passwords: Record<string, string> = {};
    for (const field of fields) {
        const input = form.elements.namedItem(field.key) as HTMLInputElement;
        if (field.type === "checkbox") args[field.key] = input.checked;
        else if (field.type === "password") {
            if (input.value) passwords[field.key] = input.value;
        } else if (field.key === "bcc") {
            const list = input.value.split(",").map((s) => s.trim()).filter(Boolean);
            if (list.length || (field.clears && account)) args.bcc = list;
        } else if (input.value.trim() === "") {
            if (field.clears && account) args[field.key] = "";
        } else if (field.type === "number") args[field.key] = Number(input.value);
        else args[field.key] = input.value.trim();
    }

    const call = async (name: string, params: Record<string, unknown>): Promise<string> => {
        const { text, failed } = await mcp.call(name, params);
        if (failed) throw new Error(text);
        return text;
    };

    let id: string;
    if (account) {
        report("Saving...");
        await call("update_account", { account: account.account, ...args });
        id = account.account;
    } else {
        report("Saving the account...");
        id = JSON.parse(await call("add_account", args)).account;
    }
    if (passwords.password) {
        report("Storing the password...");
        await call("set_password", { account: id, password: passwords.password });
    }
    if (passwords.smtp_password) {
        report("Storing the SMTP password...");
        await call("set_password", { account: id, password: passwords.smtp_password, for_sending: true });
    }

    report(`Saved. Signing in to ${String(args.host ?? (account ? host(account.imap) : ""))}...`);
    try {
        report(await testAccount(mcp, id), "ok");
    } catch (e) {
        report(`Saved, but the sign-in failed: ${e instanceof Error ? e.message : String(e)}`, "failed");
    }
}

/** Sign in, and say in one sentence what was found there. */
async function testAccount(mcp: Mcp, id: string): Promise<string> {
    const { text, failed } = await mcp.call("test_account", { account: id });
    if (failed) throw new Error(text);
    const found = JSON.parse(text);
    return `Signed in. ${found.folders} folders, ${found.inbox_messages} messages in INBOX, ${found.inbox_unread} unread.`;
}

/** The account's settings in the form's fields. */
function values(account: Account): Record<string, unknown> {
    const [host, port] = hostPort(account.imap);
    const [smtp_host, smtp_port] = hostPort(account.smtp);
    return {
        name: account.name,
        host,
        port,
        user: account.user,
        address: account.address === account.user ? "" : account.address,
        smtp_host,
        smtp_port,
        smtp_user: account.smtp_user,
        sent_folder: account.sent_folder,
        bcc: account.bcc.join(", "),
        save_to_sent: account.save_to_sent,
    };
}

function hostPort(text: string): [string, number] {
    const at = text.lastIndexOf(":");
    return [text.slice(0, at), Number(text.slice(at + 1))];
}

function host(text: string): string {
    return hostPort(text)[0];
}

function say(answer: HTMLElement, text: string, how?: "ok" | "failed"): void {
    answer.classList.toggle("ok", how === "ok");
    answer.classList.toggle("failed", how === "failed");
    fill(answer, text);
}

// ---- the spam lists -------------------------------------------------------------------------------

/** Folded away, and read from the daemon the first time it is opened. */
function spamLists(mcp: Mcp): HTMLElement {
    const box = el("div");
    const draw = async () => {
        const { text, failed } = await mcp.call("spam_lists", {});
        if (failed) {
            fill(box, el("p", { class: "answer failed" }, text));
            return;
        }
        const lists = JSON.parse(text);
        fill(
            box,
            domainList("spam", "Always spam", lists.spam ?? []),
            domainList("allowed", "Never spam", lists.allowed ?? []),
        );
    };

    const domainList = (which: string, title: string, domains: string[]): HTMLElement => {
        const answer = el("p", { class: "answer" });
        const edit = (args: Record<string, unknown>) =>
            mcp.call("edit_spam_list", { list: which, ...args })
                .then(({ text, failed }) => (failed ? say(answer, text, "failed") : draw()))
                .catch((e) => say(answer, String(e), "failed"));
        const input = el("input", { type: "text", required: true, placeholder: "a domain, or an address" });
        return el(
            "section",
            { class: "card" },
            el("h3", {}, title),
            el(
                "ul",
                { class: "items" },
                ...(domains.length
                    ? domains.map((domain) =>
                          el("li", {}, domain, el("button", { class: "link", onclick: () => edit({ remove: [domain] }) }, "Remove")),
                      )
                    : [el("li", { class: "empty" }, "Nothing listed")]),
            ),
            el(
                "form",
                {
                    class: "row",
                    onsubmit: (event: Event) => {
                        event.preventDefault();
                        edit({ add: [input.value] });
                    },
                },
                input,
                el("button", { type: "submit" }, "Add"),
            ),
            answer,
        );
    };

    const details = el(
        "details",
        {},
        el("summary", {}, "Spam lists"),
        el("p", { class: "hint" }, "Mail from a domain on the spam list is spam. The allowed list wins over every other check."),
        box,
    );
    let loaded = false;
    details.addEventListener("toggle", () => {
        if (loaded || !details.open) return;
        loaded = true;
        draw().catch((e) => fill(box, el("p", { class: "answer failed" }, String(e))));
    });
    return details;
}

main();
