// The Browser page: the free page, plus the one thing a person has to understand before they use it.
//
// `page()` builds a form for each of the three admin tools, and those forms are the whole of the
// setting up. What they cannot say is what the profile means, and that is the thing worth knowing:
// this browser is signed into whatever the profile is signed into, and an agent driving it acts as
// the person. So that is said once, at the top, where somebody deciding whether to switch the acting
// tools on will read it.

import { el } from "../libs/dom.ts";
import { type Page, page } from "../libs/page.ts";

page("browser", "Browser", {
    view: ({ status }: Page) => what_it_means(status.acting === true),
});

/** What a person should know before they leave the acting tools switched on. */
function what_it_means(acting: boolean): HTMLElement {
    return el(
        "section",
        { class: "card" },
        el("h2", {}, "What an agent can do here"),
        el(
            "p",
            {},
            "This daemon runs one Chrome window, and every agent that connects drives that same " +
                "window. It is signed into whatever its profile is signed into, so an agent acting " +
                "here acts as you: it sees the pages you would see and can press the buttons you " +
                "could press.",
        ),
        el(
            "p",
            {},
            "Point the profile at a directory of its own and the browser starts signed into " +
                "nothing, and you sign it into the few sites you want it to reach. Point it at a " +
                "profile you already use and it inherits every session in it.",
        ),
        el(
            "p",
            { class: acting ? "answer" : "answer failed" },
            acting
                ? "Acting is on: an agent can click, type, and run scripts in the page."
                : "Acting is off: an agent can read pages here and cannot touch them.",
        ),
        el(
            "p",
            { class: "muted" },
            "Switch it with Offer the acting tools, below. Off, the eleven tools that change a page " +
                "leave the agent's list entirely, rather than being offered and refused.",
        ),
    );
}
