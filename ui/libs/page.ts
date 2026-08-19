// The free page every backend gets: a status card plus one form per admin tool, each form built from
// that tool's own JSON Schema. Even a backend that ships no UI code at all still ends up with a
// page worth using.

import { statusCard } from "./card.ts";
import { el, shell } from "./dom.ts";
import { toolForm } from "./form.ts";
import { Mcp, type Tool } from "./mcp.ts";
import { openAdmin } from "./transport.ts";

export interface Page {
    mcp: Mcp;
    main: HTMLElement;
}

/**
 * Connect to a backend's admin socket and render the free part of its page.
 *
 * Views a form cannot express go in `extra`, in the manner of botparty: whatever it returns is
 * appended after the status card.
 */
export async function page(
    backend: string,
    title: string,
    extra?: (page: Page) => Promise<Node>,
): Promise<void> {
    const { main, fail } = shell(title);
    try {
        const mcp = await Mcp.open(await openAdmin(backend));
        main.append(await statusCard(mcp));

        if (extra) main.append(await extra({ mcp, main }));

        // Only daemon-marked tools become forms: `_meta["mcp-rust/admin"] === true` is the source of
        // truth, so this filters instead of guessing. Everyday tools belong to the agents; the admin
        // ones are what a person came here to change.
        const admin = (await mcp.tools()).filter(isAdmin);
        if (admin.length) {
            main.append(el("h2", {}, "Settings"));
            for (const tool of admin) main.append(toolForm(mcp, tool));
        }
    } catch (e) {
        fail(e);
    }
}

function isAdmin(tool: Tool): boolean {
    return tool._meta?.["mcp-rust/admin"] === true;
}
