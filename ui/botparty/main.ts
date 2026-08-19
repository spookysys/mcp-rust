// The free page plus the one thing a generated form cannot show: a list that stays live. Freshness
// comes from the daemon pushing on change; nothing in this file polls.

import { el, fill } from "../libs/dom.ts";
import { page, type Page } from "../libs/page.ts";

const GUESTS = "mcp://guests";

page("botparty", "Botparty", async ({ mcp }: Page) => {
    const list = el("ul", { class: "guests" });
    const card = el("section", { class: "card" }, el("h2", {}, "At the party"), list);

    await mcp.watch(GUESTS, async () => {
        const { guests = [] } = (await mcp.resource(GUESTS)) ?? {};
        fill(
            list,
            ...(guests.length
                ? guests.map((name: string) => el("li", {}, name))
                : [el("li", { class: "empty" }, "nobody yet")]),
        );
    });

    return card;
});
