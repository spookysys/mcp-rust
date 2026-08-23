// The status card. The lib builds `mcp://status` from the backend's own fields plus name, version, and
// the number of open connections, so no backend has to provide one.

import { el, fill, label } from "./dom.ts";
import type { Mcp } from "./mcp.ts";

export const STATUS = "mcp://status";

export async function statusCard(mcp: Mcp): Promise<HTMLElement> {
    const card = el("section", { class: "card" });
    const draw = async () => {
        const status = await mcp.resource(STATUS);
        const { name, version, connections, ...rest } = status ?? {};
        fill(
            card,
            el(
                "h2",
                {},
                String(name ?? "unknown"),
                el("span", { class: "muted" }, ` ${version ?? ""}`),
            ),
            el(
                "dl",
                {},
                ...rows({
                    connections: String(connections ?? 0),
                    ...rest,
                }),
            ),
        );
    };
    // The daemon pushes when the resource changes; the card redraws on the push, never on a timer. A
    // push has nobody to return a rejection to, so a failed redraw is reported rather than dropped -
    // otherwise the card goes on showing the last figures it managed to read, with nothing to say they
    // have stopped being current.
    await mcp.watch(STATUS, () => {
        draw().catch((e) => console.error("mcp: the status card stopped redrawing:", e));
    });
    return card;
}

function rows(fields: Record<string, unknown>): HTMLElement[] {
    return Object.entries(fields).flatMap(([key, value]) => [
        el("dt", {}, label(key)),
        el("dd", {}, typeof value === "object" ? JSON.stringify(value) : String(value)),
    ]);
}
