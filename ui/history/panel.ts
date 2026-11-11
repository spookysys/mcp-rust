// The three panels of the History page: the four clients, the index over them, and the archive.
//
// They are here rather than in `main.ts` for one reason: the file the browser runs boots the page as
// soon as it is loaded, so nothing that needed no DOM could be imported by a test from it. What is
// here is the work, and what is in `main.ts` is the page.
//
// The clients panel is a row per client: the path it is read from, a checkbox saying whether the
// Autodetect button may move that path, and under each row what the daemon found there. Autodetect
// fills the boxes and saves nothing, so a person sees where their history would be read from before
// it is kept. Save is the one write path, and it sends only the rows that changed.
//
// The index panel is the cache: how many conversations and turns are in it, what a read is on right
// now, and the two buttons that matter when something is wrong.
//
// The archive panel is the library's own forms for the three archive tools. The settings form starts
// at the status card's `archive` record, which is where the daemon reports the settings.
//
// Three decisions - which rows changed, which paths Autodetect may fill, and the line under a box -
// are pure functions of what the daemon reported and what the boxes hold. They are exported, and
// `panel.test.ts` is what proves them.

import { STATUS } from "../libs/card.ts";
import { el, fill } from "../libs/dom.ts";
import { toolForm } from "../libs/form.ts";
import type { Mcp, Tool } from "../libs/mcp.ts";

/** One client as the status resource describes it. */
export interface Client {
    client: string;
    label: string;
    path: string;
    autodetect: boolean;
    there: string;
    sessions: number;
    turns: number;
    newest?: string;
}

/** What one client's boxes hold now, which is what a tool takes. */
export interface Setting {
    client: string;
    path: string;
    autodetect: boolean;
}

/** What `detect` says about one client. */
interface Finding {
    client: string;
    label: string;
    found: boolean;
    path?: string;
    sessions: number;
    newest?: string;
}

/**
 * The rows a person changed since the daemon last reported them, as arguments for `set_client`.
 *
 * A row the daemon has no record of is left alone: nothing is known about it to have changed. This is
 * what makes Save one write path for four clients, and what stops it sending three calls that would
 * each write back what was already there.
 */
export function saving(now: Setting[], reported: Client[]): Setting[] {
    return now.filter((row) => {
        const was = reported.find((client) => client.client === row.client);
        if (!was) return false;
        return row.path !== was.path || row.autodetect !== was.autodetect;
    });
}

/**
 * The paths Autodetect found, for the boxes it is allowed to fill.
 *
 * A client is filled when its box is ticked and its history was actually found. An unticked box is
 * left as it is, because a path somebody set by hand is theirs, and a client found nowhere has no
 * path to fill with.
 */
export function proposed(
    findings: Finding[],
    wanted: { client: string; checked: boolean }[],
): { client: string; path: string }[] {
    return wanted
        .filter((one) => one.checked)
        .flatMap((one) => {
            const finding = findings.find((each) => each.client === one.client);
            if (!finding?.found || !finding.path) return [];
            return [{ client: one.client, path: finding.path }];
        });
}

/** One line under a client's box: what is at that path, and what the index has from it. */
export function describe(client: Client): string {
    if (!client.path) return "No path, so this history is not read.";
    const where = client.there || "not there";
    const kept = client.sessions
        ? `${client.sessions} conversations and ${client.turns} turns in the index`
        : "nothing in the index yet";
    return `${where}: ${kept}${client.newest ? `, newest ${client.newest}` : ""}.`;
}

/** One row of the panel: the client it is about, and the two controls in it. */
interface PanelRow {
    client: Client;
    path: HTMLInputElement;
    autodetect: HTMLInputElement;
    found: HTMLElement;
}

export function clientsPanel(mcp: Mcp, status: Record<string, unknown>): HTMLElement {
    const clients = () => (status.clients as Client[] | undefined) ?? [];
    const answer = el("p", { class: "answer" });

    const rows: PanelRow[] = clients().map((client) => {
        const path = el("input", { id: `history-path-${client.client}`, type: "text", value: client.path, size: 58 });
        const autodetect = el("input", { type: "checkbox", checked: client.autodetect });
        return { client, path, autodetect, found: el("p", { class: "hint" }, describe(client)) };
    });
    const setting = (row: PanelRow): Setting => ({
        client: row.client.client,
        path: row.path.value,
        autodetect: row.autodetect.checked,
    });

    /** Fill the box of every client whose checkbox is ticked, and keep nothing. */
    const autodetectChecked = () => {
        const chosen = rows.filter((row) => row.autodetect.checked);
        if (!chosen.length) {
            say(answer, "Tick the clients you want looked for first.", true);
            return;
        }
        say(
            answer,
            `Looking for ${chosen.map((row) => row.client.label).join(", ")}...`,
            false,
            true,
        );
        mcp.call("detect", { clients: chosen.map((row) => row.client.client) })
            .then(({ text, failed }) => {
                const findings = parse(text).found ?? [];
                const fills = proposed(
                    findings,
                    rows.map((row) => ({
                        client: row.client.client,
                        checked: row.autodetect.checked,
                    })),
                );
                for (const fill of fills) {
                    const row = rows.find((each) => each.client.client === fill.client);
                    if (row) row.path.value = fill.path;
                }
                say(
                    answer,
                    failed || !fills.length
                        ? (parse(text).note ?? text)
                        : `Filled in ${fills.map((one) => one.client).join(", ")}. Save changes to `
                          + "keep it.",
                    failed,
                );
            })
            .catch((e) => say(answer, String(e), true));
    };

    /** Save the rows that differ from what the daemon last reported. */
    const save = () => {
        const changed = saving(
            rows.map(setting),
            clients(),
        );
        if (!changed.length) {
            say(answer, "Nothing has changed.", false);
            return;
        }
        say(answer, "Saving...", false, true);
        Promise.all(changed.map((one) => mcp.call("set_client", { ...one })))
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
    let first = true;
    mcp.watch(STATUS, () => {
        if (first) {
            first = false;
            return;
        }
        mcp.resource(STATUS)
            .then((latest) => {
                status.clients = latest?.clients ?? [];
                for (const row of rows) {
                    const fresh = clients().find((client) => client.client === row.client.client);
                    if (!fresh) continue;
                    if (row.path.value === row.client.path) row.path.value = fresh.path;
                    if (row.autodetect.checked === row.client.autodetect) row.autodetect.checked = fresh.autodetect;
                    row.client = fresh;
                    fill(row.found, describe(fresh));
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
        ...rows.map((row) =>
            el(
                "div",
                { class: "field" },
                el("label", { for: row.path.id }, row.client.label),
                // The path and its checkbox share a line: the box goes at the right of the thing it
                // governs, not on a line of its own under it. `.row` is the app's horizontal line,
                // the same one a form's buttons sit on, so this needs no styling of its own.
                el(
                    "div",
                    { class: "row" },
                    row.path,
                    el("label", { class: "check" }, row.autodetect, el("span", {}, "Autodetect")),
                ),
                row.found,
            ),
        ),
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
}

export function indexPanel(mcp: Mcp, reading: Mcp, status: Record<string, unknown>): HTMLElement {
    const answer = el("p", { class: "answer" });
    const reading_line = el("p", { class: "hint" });
    const held = el("div");
    const trouble = el("p", { class: "answer failed", role: "status" });
    const forget = button(mcp, "forget_index", {}, "Throwing the index away", "Throw the index away");

    const draw = () => {
        const index = (status.index as Record<string, unknown> | undefined) ?? {};
        const counts = (index.by_client as Record<string, { sessions: number; turns: number }>) ?? {};
        // The size is the daemon's, because only it can see the file. It is the whole file, free
        // pages included, which is the number a person would see in a file manager.
        const facts = [el("dt", {}, "turns"), el("dd", {}, String(index.turns ?? 0))];
        if (index.on_disk) facts.push(el("dt", {}, "on disk"), el("dd", {}, String(index.on_disk)));
        fill(
            held,
            el("dl", {}, ...facts),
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
            reading_line,
            index.reading
                ? `Reading now: ${String(index.saying ?? "")}`
                : index.at
                  ? `Last read ${String(index.at)}.`
                  : "Nothing has been read yet.",
        );
        fill(trouble, [index.problem, ...(Array.isArray(index.trouble) ? index.trouble : [])].filter(Boolean).join("\n"));
        // Throwing the index away is refused while something is reading it, so the button is not
        // offered then. A button that can only answer "no" is worse than one that says why it is off.
        forget.disabled = Boolean(index.reading);
        forget.title = index.reading
            ? "A read is running; the index can be thrown away once it finishes."
            : "";
    };
    draw();

    /** Run a tool from a button, and put its answer on the panel's one line. */
    function button(
        on: Mcp,
        name: string,
        args: Record<string, unknown>,
        running: string,
        text: string,
    ): HTMLButtonElement {
        const made = el(
            "button",
            { type: "button", class: name === "forget_index" ? "" : "primary" },
            text,
        );
        const run = () => {
            say(answer, `${running}...`, false, true);
            on.call(name, args)
                .then(({ text: said, failed }: { text: string; failed: boolean }) =>
                    say(answer, said, failed),
                )
                .catch((e: unknown) => say(answer, String(e), true));
        };
        // A button that destroys something asks with a second click, the same way a form's does: the
        // first changes the words, the second runs, and a click anywhere else puts them back. The
        // index is a cache and comes back from a read, but that read is minutes long.
        if (name === "forget_index") {
            let armed = false;
            const away = (event: Event) => {
                if (event.target !== made) disarm();
            };
            const disarm = () => {
                armed = false;
                made.classList.remove("danger");
                fill(made, text);
                document.removeEventListener("click", away);
            };
            made.addEventListener("click", () => {
                if (!armed) {
                    armed = true;
                    made.classList.add("danger");
                    fill(made, `${text}?`);
                    // Added after this click has finished travelling, or the click that armed the
                    // button would also be the click away from it, and it would disarm at once.
                    setTimeout(() => document.addEventListener("click", away), 0);
                    return;
                }
                disarm();
                run();
            });
        } else {
            made.addEventListener("click", run);
        }
        return made;
    }

    let first = true;
    mcp.watch(STATUS, () => {
        if (first) {
            first = false;
            return;
        }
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
            "A cache, built from the four histories and the archive, and rebuildable from them at " +
                "any time: throwing it away loses nothing of anybody's conversations.",
        ),
        held,
        reading_line,
        trouble,
        el(
            "div",
            { class: "row" },
            button(reading, "refresh", { wait: 25 }, "Reading what is new", "Read what is new"),
            forget,
        ),
        answer,
    );
}

/** The tools the archive panel draws, in the order it draws them. */
export const ARCHIVE = ["set_archive", "plan_archive", "restore_chat"];

export function archivePanel(mcp: Mcp, tools: Tool[], status: Record<string, unknown>): HTMLElement {
    const settings = (status.archive as Record<string, unknown> | undefined) ?? {};
    const tool = (name: string) => tools.find((one) => one.name === name);
    const [set, plan, restore] = ARCHIVE.map(tool);
    return el(
        "section",
        { class: "card" },
        el("h2", {}, "Archive"),
        el(
            "p",
            { class: "note" },
            "Moves old conversations off this machine to an rclone destination, such as a folder on " +
                "Google Drive, and keeps them searchable here. Each read of the histories moves what " +
                "is due while the archive is on. Look at what is due before you turn it on.",
        ),
        set ? toolForm(mcp, set, settings, "open") : null,
        plan ? toolForm(mcp, plan, {}, "open") : null,
        restore ? toolForm(mcp, restore) : null,
    );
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
