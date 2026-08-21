// The whole page for the demo backend, and the file to copy when you write your own.
//
// `page()` gives the free part: the status card, and a form for each tool on the admin door. The
// callback below adds what a form cannot - here, a list of notes that stays live. Whatever node it
// returns is placed under the status card.
//
// The page opens the admin door by convention. Nothing polls: `mcp.watch` subscribes, the daemon says
// when the notebook changed, and the callback runs again.

import { el, fill } from "../libs/dom.ts";
import { page, type Page } from "../libs/page.ts";

const NOTES = "mcp://notes";

page("demo", "Demo", async ({ mcp }: Page) => {
    const list = el("ul", { class: "items" });
    const card = el("section", { class: "card" }, el("h2", {}, "The notebook"), list);

    const draw = async () => {
        const { notes = [] } = (await mcp.resource(NOTES)) ?? {};
        fill(
            list,
            ...(notes.length
                ? notes.map((text: string) => el("li", {}, text))
                : [el("li", { class: "empty" }, "nothing written yet")]),
        );
    };
    // The daemon can drop the connection mid-redraw, so the rejection is caught here rather than
    // reaching the frame as an unhandled one.
    await mcp.watch(NOTES, () => {
        draw().catch(() => {});
    });

    return card;
});
