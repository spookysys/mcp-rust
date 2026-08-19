// What every backend gets for free: a status card, and a form for each admin tool, generated from that
// tool's own JSON Schema. A backend with no UI code of its own still has a usable page.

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
 * Boot a page against a backend's admin socket and render the free part.
 *
 * `extra` is where a bespoke view goes — see botparty. Anything it returns is appended.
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

        // Everyday tools are the agent's business, not a form's; the admin ones are exactly the things
        // a person came here to change. The daemon marks them, so this is a filter rather than a guess.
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
