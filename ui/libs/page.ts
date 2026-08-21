// The free page every backend gets: a status card, plus one form per tool on the door it opens, each
// form built from that tool's JSON Schema. A backend that ships no UI code of its own still gets a
// usable page from this.

import { statusCard } from "./card.ts";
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
        main.append(await statusCard(mcp));

        if (extra) main.append(await extra({ mcp, main }));

        // Every tool on this door becomes a form. There is nothing to filter: the admin door serves the
        // settings tools and only those, so being listed here is what makes a tool a setting.
        const tools = await mcp.tools();
        if (tools.length) {
            main.append(el("h2", {}, "Settings"));
            for (const tool of tools) main.append(toolForm(mcp, tool));
        }
    } catch (e) {
        fail(e);
    }
}
