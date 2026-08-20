// The whole page for a backend, and **the file to copy when you write your own**.
//
// Two things happen here, and only the second one is code you have to write:
//
//   1. `page()` gives you the free part: a status card that the daemon pushes updates to, and one form
//      per tool on the door it opened, each form generated from that tool's own JSON Schema. A backend
//      that stops here still gets a usable page. `page("demo", "Demo")` on its own gives you that.
//
//   2. The callback below adds what a generated form cannot express - here, a list that stays live.
//      Whatever node it returns is placed under the status card.
//
// The page opens the **admin** door, because that is where a backend puts the knobs a person turns.
// That is a convention between backends and this file; the daemon has no idea what "admin" means.
//
// Nothing here polls. `mcp.watch` subscribes, the daemon says when the resource changed, and the
// callback runs again. With nobody watching, the daemon does no work at all.

import { el, fill } from "../libs/dom.ts";
import { page, type Page } from "../libs/page.ts";

const NOTES = "mcp://notes";

page("demo", "Demo", async ({ mcp }: Page) => {
    const list = el("ul", { class: "guests" });
    const card = el("section", { class: "card" }, el("h2", {}, "The notebook"), list);

    await mcp.watch(NOTES, async () => {
        const { notes = [] } = (await mcp.resource(NOTES)) ?? {};
        fill(
            list,
            ...(notes.length
                ? notes.map((text: string) => el("li", {}, text))
                : [el("li", { class: "empty" }, "nothing written yet")]),
        );
    });

    return card;
});
