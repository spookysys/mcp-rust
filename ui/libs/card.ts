// The status card. The lib builds `mcp://status` from the backend's own fields plus name, version, and
// the number of open connections, so no backend has to provide one.

import { el, fill, view } from "./dom.ts";
import type { Mcp } from "./mcp.ts";

export const STATUS = "mcp://status";

export async function statusCard(
    mcp: Mcp,
    initial?: Record<string, unknown>,
): Promise<HTMLElement> {
    const card = el("section", { class: "card" });
    const render = (status: Record<string, unknown> | undefined) => {
        const { name, version, connections, ...rest } = status ?? {};
        fill(
            card,
            el(
                "h2",
                {},
                String(name ?? "unknown"),
                el("span", { class: "muted" }, ` ${version ?? ""}`),
            ),
            view({ connections: connections ?? 0, ...brief(rest) }),
        );
    };
    const draw = async () => render(await mcp.resource(STATUS));
    let first = initial !== undefined;
    // The daemon pushes when the resource changes; the card redraws on the push, never on a timer. A
    // push has nobody to return a rejection to, so a failed redraw is reported rather than dropped -
    // otherwise the card goes on showing the last figures it managed to read, with nothing to say they
    // have stopped being current.
    await mcp.watch(STATUS, () => {
        if (first) {
            first = false;
            render(initial);
            return;
        }
        draw().catch((e) => console.error("mcp: the status card stopped redrawing:", e));
    });
    return card;
}

/**
 * The card is a summary. A list of records is shown by name, because the picker under the card is
 * where one of them is looked at and changed; everything else is shown as it is.
 */
function brief(fields: Record<string, unknown>): Record<string, unknown> {
    return Object.fromEntries(
        Object.entries(fields).map(([key, value]) => [
            key,
            Array.isArray(value) && value.some((item) => typeof item === "object" && item !== null)
                ? value.map((item) => String(item?.name ?? item?.[key.replace(/s$/, "")] ?? "?")).join(", ")
                : value,
        ]),
    );
}
