// The free page every backend gets: a status card, a panel for each kind of record the status lists,
// and a card of every other tool on the door, each built from its tool's JSON Schema. A backend that
// ships no UI code of its own still gets a usable page from this.
//
// A status list of records is a kind of thing a person keeps: `accounts`, each with an `account`. The
// tools that act on one are named for it, `add_account`, `update_account`, `test_account`,
// `remove_account`, and that name is what places them on the panel: `add` is the form behind "New",
// `update` is the form behind an existing one, and any other verb is a button beside the picker. So
// the Mail page gets an accounts panel with a dropdown, Add, Save, Test and Remove, from the names
// alone, and a backend with a different kind of record gets the same panel for it.
//
// Every other tool goes in a card under the heading the backend gave it with `Tool::grouped`, in the
// order the backend declares them, and a tool with no heading goes under "Tools".
//
// Last, folded shut, one card per door with what an agent is offered there, as the bytes it gets. A
// person at this page came for the settings, so the listing stays out of the way and the doors are
// opened only when somebody opens the fold. The status names the doors, and `doors.ts` lists them.

import { STATUS, statusCard } from "./card.ts";
import { el, fill, label, shell } from "./dom.ts";
import { doorCards } from "./doors.ts";
import { type Under, recordsKeyedBy, toolForm } from "./form.ts";
import { Mcp, type Tool } from "./mcp.ts";
import { openDoor } from "./transport.ts";

export interface Page {
    mcp: Mcp;
    main: HTMLElement;
}

/**
 * Connect to one of a backend's doors - `admin` unless told otherwise - and build the page.
 *
 * A view a form cannot express goes in `extra`: whatever it returns is placed after the status card.
 */
export async function page(
    backend: string,
    title: string,
    extra?: (page: Page) => Promise<Node>,
    door?: string,
): Promise<void> {
    const { main, fail } = shell(title);
    try {
        const mcp = await Mcp.open(await openDoor(backend, door));

        // The card and the tool listing need nothing from each other, so both round trips are in flight
        // before either is awaited. Each one is a Cockpit round trip, the only wait a person sees here.
        const card = statusCard(mcp);
        const listing = mcp.tools();
        // Marks the listing's rejection handled if the card throws first. The await below still throws,
        // so `fail` still runs; this only keeps a second rejection from reaching the frame unhandled.
        listing.catch(() => {});

        main.append(await card);

        // `extra` is handed `main` and may append to it directly, so it runs once the card is in place.
        // What it returns belongs under the card.
        if (extra) main.append(await extra({ mcp, main }));

        const tools = await listing;
        // The card's own fields are about the daemon, never a setting, so they preset nothing: a form
        // with a `name` box would otherwise start at the daemon's name.
        const {
            name: _name,
            version: _version,
            connections: _connections,
            doors = [],
            ...status
        } = (await mcp.resource(STATUS)) ?? {};

        // Every tool named `<verb>_<key>` for a kind of record goes on that kind's panel.
        let rest = tools;
        for (const key of recordKeys(status)) {
            const own = rest.filter((tool) => verb(tool, key) !== undefined);
            rest = rest.filter((tool) => !own.includes(tool));
            if (own.length) main.append(recordPanel(mcp, key, own, status));
        }

        // Everything else, one card per heading, each tool folded under its title in the order the
        // backend declares them.
        const headings = [...new Set(rest.map((tool) => tool._meta?.group ?? "Tools"))];
        for (const heading of headings) {
            main.append(
                el(
                    "section",
                    { class: "card" },
                    el("h2", {}, heading),
                    ...rest
                        .filter((tool) => (tool._meta?.group ?? "Tools") === heading)
                        .map((tool) => toolForm(mcp, tool, status)),
                ),
            );
        }

        if (doors.length) {
            const inside = el("div");
            const fold = el(
                "details",
                { class: "part" },
                el("summary", {}, "Information for developers"),
                inside,
            );
            fold.addEventListener(
                "toggle",
                () => {
                    if (!fold.open) return;
                    fill(inside, el("p", { class: "muted" }, "Asking each door..."));
                    doorCards(backend, doors)
                        .then((cards) => fill(inside, ...cards))
                        .catch((e) => fill(inside, el("p", { class: "answer failed" }, String(e))));
                },
                { once: true },
            );
            main.append(fold);
        }
    } catch (e) {
        fail(e);
    }
}

/** The record keys the status lists: `account` for an `accounts` list whose records carry it. */
function recordKeys(status: Record<string, unknown>): string[] {
    return Object.keys(status)
        .filter((list) => list.endsWith("s"))
        .map((list) => list.slice(0, -1))
        .filter((key) => recordsKeyedBy(key, status) !== undefined);
}

function capital(word: string): string {
    return word.charAt(0).toUpperCase() + label(word.slice(1));
}

/** `add` for `add_account` when the key is `account`; `undefined` for a tool not named for the key. */
function verb(tool: Tool, key: string): string | undefined {
    const suffix = `_${key}`;
    return tool.name.endsWith(suffix) ? tool.name.slice(0, -suffix.length) : undefined;
}

/**
 * The panel for one kind of record: a dropdown of "New" and every record, the form that applies to
 * what is picked, and a button for each other action on a picked record.
 */
function recordPanel(
    mcp: Mcp,
    key: string,
    tools: Tool[],
    status: Record<string, unknown>,
): HTMLElement {
    const NEW = "";
    const select = el("select", { class: "picker" });
    const records = () => recordsKeyedBy(key, status) ?? [];
    const picked = (): Record<string, unknown> =>
        records().find((record) => String(record[key]) === select.value) ?? {};
    const options = () => {
        const was = select.value;
        fill(
            select,
            el("option", { value: NEW, selected: was === NEW }, `New ${key}`),
            ...records().map((record) =>
                el(
                    "option",
                    { value: String(record[key]), selected: String(record[key]) === was },
                    String(record.name ?? record[key]),
                ),
            ),
        );
    };
    options();
    const answer = el("p", { class: "answer" });
    const under: Under = { key, select, record: picked, answer };

    const add = tools.find((tool) => verb(tool, key) === "add");
    const update = tools.find((tool) => verb(tool, key) === "update");
    const actions = tools.filter((tool) => tool !== add && tool !== update);

    const adding = add ? toolForm(mcp, add, status, "open", undefined, `Add ${key}`) : null;
    const editing = update ? toolForm(mcp, update, status, "open", under, "Save changes") : null;
    const buttons = el(
        "div",
        { class: "actions" },
        ...actions.map((tool) =>
            toolForm(mcp, tool, status, "button", under, capital(verb(tool, key) ?? tool.name)),
        ),
    );
    // With "New" picked there is no record to act on, so the action buttons are greyed out rather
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
        el("h2", {}, label(`${key}s`)),
        el("div", { class: "pick" }, select, buttons),
        answer,
        adding,
        editing,
    );

    // A record added or removed shows up in the dropdown on the daemon's push. The picked one stays
    // picked, and a form being edited is left alone. A picked record that is gone leaves the dropdown
    // on "New", and the forms follow it as if a person had picked that.
    mcp.watch(STATUS, () => {
        mcp.resource(STATUS)
            .then((latest) => {
                status[`${key}s`] = latest?.[`${key}s`] ?? [];
                const was = select.value;
                options();
                if (select.value !== was) select.dispatchEvent(new Event("change"));
            })
            .catch((e) => console.error("mcp: the panel stopped following the daemon:", e));
    }).catch((e) => console.error("mcp: the panel could not subscribe:", e));
    return panel;
}
