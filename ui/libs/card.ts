// The free status card: the spine synthesises `mcp://status` from the backend's `status()` plus what
// only the spine knows - name, version, open connections - so no backend has to ask for one.

import { el, fill } from "./dom.ts";
import type { Mcp } from "./mcp.ts";

const STATUS = "mcp://status";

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
    // The daemon announces real changes; the card redraws on the push, never on a timer.
    await mcp.watch(STATUS, () => {
        draw().catch(() => {});
    });
    return card;
}

function rows(fields: Record<string, unknown>): HTMLElement[] {
    return Object.entries(fields).flatMap(([key, value]) => [
        el("dt", {}, key.replace(/_/g, " ")),
        el("dd", {}, typeof value === "object" ? JSON.stringify(value) : String(value)),
    ]);
}
