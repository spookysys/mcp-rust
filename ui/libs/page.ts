// The free page every backend gets: a status card, plus one form per tool on the door it opens, each
// form built from that tool's JSON Schema. A backend that ships no UI code of its own still gets a
// usable page from this.

import { STATUS, statusCard } from "./card.ts";
import { el, shell } from "./dom.ts";
import { toolForm } from "./form.ts";
import { Mcp } from "./mcp.ts";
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

        // Every tool on this door becomes a form. There is nothing to filter: the admin door serves the
        // settings tools and only those, so being listed here is what makes a tool a setting. A form
        // starts at what the status card reports under the same names, so a setting the card shows as
        // on is shown as on in its form too.
        const tools = await listing;
        if (tools.length) {
            const status = (await mcp.resource(STATUS)) ?? {};
            main.append(el("h2", {}, "Settings"));
            for (const tool of tools) main.append(toolForm(mcp, tool, status));
        }
    } catch (e) {
        fail(e);
    }
}
