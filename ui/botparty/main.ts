// The free page, plus the one thing a generated form cannot express: a live list. It updates because
// the daemon pushes when the list changes — nothing here polls.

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
