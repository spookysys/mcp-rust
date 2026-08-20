// The free page every backend gets: a status card plus one form per tool on the door it opened, each
// form built from that tool's own JSON Schema. Even a backend that ships no UI code at all still ends
// up with a page worth using.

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
 * Connect to one of a backend's doors — `admin` unless told otherwise — and render the free part of
 * its page.
 *
 * Views a form cannot express go in `extra`, in the manner of botparty: whatever it returns is
 * appended after the status card.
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

        // Every tool on this door becomes a form, with nothing to filter and no marker to read: the
        // admin door serves the knobs and only the knobs, so being listed here is what qualifies a
        // tool. Anything else an agent should be doing lives behind a different door entirely.
        const tools = await mcp.tools();
        if (tools.length) {
            main.append(el("h2", {}, "Settings"));
            for (const tool of tools) main.append(toolForm(mcp, tool));
        }
    } catch (e) {
        fail(e);
    }
}
