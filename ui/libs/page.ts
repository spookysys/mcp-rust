// The free page every backend gets: a status card, one card per group of tools, and a fold with what
// each door serves. A backend that ships no page code of its own still gets a usable page.
//
// The library renders what a backend declares and guesses nothing. A tool says which card it belongs
// on with `Tool::grouped`, and the cards stand in the order the backend declares their tools. A tool
// with no heading goes under "Tools".
//
// What a form cannot express goes in the page's own `view`, with the tools it draws itself named in
// `own` so they are not drawn twice. `ui/imap/main.ts` builds its accounts panel that way: a picker
// over the accounts the status reports, and the four account tools under it.

import { STATUS, statusCard } from "./card.ts";
import { el, fill, shell } from "./dom.ts";
import { doorCards } from "./doors.ts";
import { toolForm } from "./form.ts";
import { Mcp, type Tool } from "./mcp.ts";
import { openDoor } from "./transport.ts";

/** What a page's own view is handed. */
export interface Page {
    mcp: Mcp;
    /** The page's root. A view may append to it directly, or return a node to be placed. */
    main: HTMLElement;
    /** What `mcp://status` reported when the page was built. */
    status: Record<string, unknown>;
    /** Every tool on the door, in the order the backend declares them. */
    tools: Tool[];
}

export interface Options {
    /** Which door to open. `admin` by convention, where a backend keeps its settings tools. */
    door?: string;
    /** The names of the tools the view draws itself. The generic cards leave them out. */
    own?: string[];
    /**
     * The names of the tools whose form stands open on its card rather than folded under the tool's
     * title. For a setting a person must see without opening anything, such as which tools an agent
     * gets and whether it has to ask first.
     */
    open?: string[];
    /** A view of the backend's own, placed after the status card. */
    view?: (page: Page) => Node | Promise<Node>;
    /**
     * A paragraph under one heading, by that heading's name, saying what its tools are for. A tool's
     * own description says what that tool does; this is the sentence a person needs before any of
     * them makes sense, and no tool can carry it because it is about the group.
     */
    notes?: Record<string, string>;
}

/** Connect to one of a backend's doors and build the page. */
export async function page(backend: string, title: string, options: Options = {}): Promise<void> {
    const { main, fail } = shell(title);
    try {
        const mcp = await Mcp.open(await openDoor(backend, options.door));

        // The card and the tool listing need nothing from each other, so both round trips are in
        // flight before either is awaited. Each one is a Cockpit round trip, the only wait here.
        const initial = mcp.resource(STATUS);
        const listing = mcp.tools();
        // Marks the listing's rejection handled if the card throws first. The await below still
        // throws, so `fail` still runs; this only keeps a second rejection reaching the frame.
        listing.catch(() => {});

        const read = await initial;
        main.append(await statusCard(mcp, read));

        const tools = await listing;
        // The card's own fields are about the daemon, never a setting, so they preset nothing: a
        // form with a `name` box would otherwise start at the daemon's name.
        const {
            name: _name,
            version: _version,
            connections: _connections,
            doors = [],
            ...status
        } = read ?? {};

        if (options.view) main.append(await options.view({ mcp, main, status, tools }));

        // One card per heading, each tool folded under its title unless the page opens it, the cards in
        // the order the backend declares their tools.
        const own = new Set(options.own ?? []);
        const open = new Set(options.open ?? []);
        const rest = tools.filter((tool) => !own.has(tool.name));
        const headings = [...new Set(rest.map((tool) => tool._meta?.group ?? "Tools"))];
        for (const heading of headings) {
            const note = options.notes?.[heading];
            main.append(
                el(
                    "section",
                    { class: "card" },
                    el("h2", {}, heading),
                    note ? el("p", { class: "note" }, note) : null,
                    ...rest
                        .filter((tool) => (tool._meta?.group ?? "Tools") === heading)
                        .map((tool) =>
                            toolForm(mcp, tool, status, open.has(tool.name) ? "open" : "folded"),
                        ),
                ),
            );
        }

        // Last, folded shut, what an agent is offered at each door. A person at this page came for
        // the settings, so nothing is asked until somebody opens the fold.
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
