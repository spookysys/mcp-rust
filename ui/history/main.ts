// The History page: the four clients, where each one's history is, and the index over them.
//
// Two panels are drawn here rather than by the library, because both are about a list the status
// reports and neither is a form.
//
// The clients panel is a row per client: the path it is read from, a checkbox saying whether the
// Autodetect button may move that path, and under each row what the daemon found there. Autodetect
// fills the boxes and saves nothing, so a person sees where their history would be read from before
// it is kept. Save is the one write path, and it sends only the rows that changed.
//
// The index panel is the cache: how many conversations and turns are in it, what a read is on right
// now, and the two buttons that matter when something is wrong - read what is new, and throw it away
// so that the next read builds it again out of the clients' own stores.
//
// Nothing here shows a conversation. This page is where the daemon is pointed; reading is what the
// tools on the other door are for.

import { STATUS } from "../libs/card.ts";
import { el, fill } from "../libs/dom.ts";
import { type Page, page } from "../libs/page.ts";
import type { Mcp } from "../libs/mcp.ts";

/** The tools this page draws itself, so the library does not draw them again. */
const OWN = ["detect", "set_client", "forget_index", "refresh", "who"];

page("history", "Chat history", {
    own: OWN,
    view: ({ mcp, status }: Page) =>
        el("div", {}, clientsPanel(mcp, status), indexPanel(mcp, status)),
});

/** One client as the status resource describes it. */
interface Client {
    client: string;
    label: string;
    path: string;
    autodetect: boolean;
    there: string;
    sessions: number;
    turns: number;
    newest?: string;
}

interface Row {
    client: Client;
    path: HTMLInputElement;
    autodetect: HTMLInputElement;
    found: HTMLElement;
}

function clientsPanel(mcp: Mcp, status: Record<string, unknown>): HTMLElement {
    const clients = () => (status.clients as Client[] | undefined) ?? [];
    const answer = el("p", { class: "answer" });
    const rows: Row[] = [];

    const row = (client: Client): Row => {
        const path = el("input", { type: "text", value: client.path, size: 58 });
        const autodetect = el("input", { type: "checkbox", checked: client.autodetect });
        const found = el("p", { class: "hint" }, describe(client));
        const made = { client, path, autodetect, found };
        rows.push(made);
        return made;
    };

    /** Fill the box of every client whose checkbox is ticked, and keep nothing. */
    const autodetectChecked = () => {
        const chosen = rows.filter((one) => one.autodetect.checked).map((one) => one.client.client);
        if (!chosen.length) {
            say(answer, "Tick the clients you want looked for first.", true);
            return;
        }
        say(answer, `Looking for ${chosen.join(", ")}...`, false, true);
        mcp.call("detect", { clients: chosen })
            .then(({ text, failed }) => {
                const found = parse(text).found ?? [];
                for (const finding of found) {
                    const one = rows.find((row) => row.client.client === finding.client);
                    if (one && finding.path) one.path.value = finding.path;
                }
                const filled = found.filter((one) => one.found);
                say(
                    answer,
                    failed || !filled.length
                        ? parse(text).note ?? text
                        : `Filled in ${filled.map((one) => one.client).join(", ")}. Save changes to keep it.`,
                    failed,
                );
            })
            .catch((e) => say(answer, String(e), true));
    };

    /** Save the rows that differ from what the daemon last reported. */
    const save = () => {
        const changed = rows.filter(
            (one) =>
                one.path.value !== one.client.path ||
                one.autodetect.checked !== one.client.autodetect,
        );
        if (!changed.length) {
            say(answer, "Nothing has changed.", false);
            return;
        }
        say(answer, "Saving...", false, true);
        Promise.all(
            changed.map((one) =>
                mcp.call("set_client", {
                    client: one.client.client,
                    path: one.path.value,
                    autodetect: one.autodetect.checked,
                }),
            ),
        )
            .then((answers) =>
                say(
                    answer,
                    answers.map((one) => one.text).join("\n"),
                    answers.some((one) => one.failed),
                ),
            )
            .catch((e) => say(answer, String(e), true));
    };

    // What the daemon reports changes as the index moves, so the lines under the boxes follow it.
    // The boxes themselves are left alone: a path somebody is half way through typing is theirs.
    mcp.watch(STATUS, () => {
        mcp.resource(STATUS)
            .then((latest) => {
                status.clients = latest?.clients ?? [];
                for (const one of rows) {
                    const fresh = clients().find((client) => client.client === one.client.client);
                    if (!fresh) continue;
                    one.client = fresh;
                    fill(one.found, describe(fresh));
                }
            })
            .catch((e) => console.error("history: could not re-read the clients:", e));
    }).catch((e) => console.error("history: could not subscribe:", e));

    return el(
        "section",
        { class: "card" },
        el("h2", {}, "Clients"),
        el(
            "p",
            { class: "note" },
            "Where each agent keeps its history. OpenCode keeps one database file; the other three " +
                "keep a directory of conversations. Autodetect looks in the places each client " +
                "usually uses and fills the box; nothing is saved until you save.",
        ),
        ...rows.map(rowView),
        el(
            "div",
            { class: "row" },
            el(
                "button",
                { type: "button", class: "primary", onclick: autodetectChecked },
                "Autodetect checked",
            ),
            el("button", { type: "button", onclick: save }, "Save changes"),
        ),
        answer,
    );

    function rowView(one: Row): HTMLElement {
        return el(
            "div",
            { class: "field" },
            el("label", { class: "field" }, el("span", {}, one.client.label), one.path),
            el(
                "label",
                { class: "check" },
                one.autodetect,
                el("span", {}, "let Autodetect move this"),
            ),
            one.found,
        );
    }
}

/** One line under a client's box: what is at that path, and what the index has from it. */
function describe(client: Client): string {
    if (!client.path) return "No path, so this history is not read.";
    const where = client.there || "not there";
    const kept = client.sessions
        ? `${client.sessions} conversations and ${client.turns} turns in the index`
        : "nothing in the index yet";
    return `${where}: ${kept}${client.newest ? `, newest ${client.newest}` : ""}.`;
}

function indexPanel(mcp: Mcp, status: Record<string, unknown>): HTMLElement {
    const answer = el("p", { class: "answer" });
    const reading = el("p", { class: "hint" });
    const held = el("div");

    const draw = () => {
        const index = (status.index as Record<string, unknown> | undefined) ?? {};
        const counts = (index.by_client as Record<string, { sessions: number; turns: number }>) ?? {};
        fill(
            held,
            el("dl", {}, el("dt", {}, "turns"), el("dd", {}, String(index.turns ?? 0))),
            ...Object.entries(counts).map(([client, one]) =>
                el(
                    "dl",
                    {},
                    el("dt", {}, `${client} conversations`),
                    el("dd", {}, `${one.sessions}, holding ${one.turns} turns`),
                ),
            ),
        );
        fill(
            reading,
            index.reading
                ? `Reading now: ${String(index.saying ?? "")}`
                : index.at
                  ? `Last read ${String(index.at)}.`
                  : "Nothing has been read yet.",
        );
    };
    draw();

    const button = (name: string, args: Record<string, unknown>, running: string, text: string) =>
        el(
            "button",
            {
                type: "button",
                class: name === "forget_index" ? "" : "primary",
                onclick: () => {
                    say(answer, `${running}...`, false, true);
                    mcp.call(name, args)
                        .then(({ text, failed }) => say(answer, text, failed))
                        .catch((e) => say(answer, String(e), true));
                },
            },
            text,
        );

    mcp.watch(STATUS, () => {
        mcp.resource(STATUS)
            .then((latest) => {
                status.index = latest?.index ?? {};
                draw();
            })
            .catch((e) => console.error("history: could not re-read the index:", e));
    }).catch((e) => console.error("history: could not subscribe:", e));

    return el(
        "section",
        { class: "card" },
        el("h2", {}, "Index"),
        el(
            "p",
            { class: "note" },
            "A cache, built from the four histories and rebuildable from them at any time: throwing " +
                "it away loses nothing of anybody's conversations.",
        ),
        held,
        reading,
        el(
            "div",
            { class: "row" },
            button("refresh", { wait: 25 }, "Reading what is new", "Read what is new"),
            button("forget_index", {}, "Throwing the index away", "Throw the index away"),
        ),
        answer,
    );
}

/** What `detect` says about one client. */
interface Finding {
    client: string;
    label: string;
    found: boolean;
    path?: string;
    sessions: number;
    newest?: string;
    "what it looked at": string;
}

/** A tool's answer as JSON, or an empty object when it answered in sentences. */
function parse(text: string): { found?: Finding[]; note?: string; [field: string]: unknown } {
    try {
        return JSON.parse(text);
    } catch {
        return {};
    }
}

/** Show what a button's answer was, or that it is still running. */
function say(answer: HTMLElement, text: string, failed: boolean, running = false): void {
    answer.classList.toggle("failed", failed);
    answer.classList.toggle("running", running);
    fill(answer, text);
}
