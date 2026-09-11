// The Browser page: the free page, plus the one thing a person has to understand before they use it.
//
// `page()` builds a form for each admin tool, and those forms are the whole of the setting up. What
// they cannot say is what the profile means, and that is the thing worth knowing: this browser is
// signed into whatever the profile is signed into, and an agent driving it acts as the person. So that
// is said once, at the top, where somebody deciding what to offer an agent will read it. The consent
// switches stand open under it: which tools an agent gets is a decision a person should see without
// opening a fold.

import { el } from "../libs/dom.ts";
import { type Page, page } from "../libs/page.ts";

page("browser", "Browser", {
    open: ["offer_tools"],
    view: ({ status }: Page) => what_it_means(status),
});

/** What a person should know before they decide what an agent may do here. */
function what_it_means(status: Record<string, unknown>): HTMLElement {
    const acting = status.acting !== "hidden";
    const scripting = status.scripting !== "hidden";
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
            {},
            "A desktop app built on Chromium, such as an Electron app, can be driven the same way. " +
                "Name it below with its data directory, and an agent can start it beside the " +
                "browser, read its windows, and act in them as you. Close the app on your desktop " +
                "first: like Chrome, it allows one instance per data directory.",
        ),
        el(
            "p",
            { class: acting ? "answer" : "answer failed" },
            acting
                ? scripting
                    ? "An agent can click, type, and run scripts in the page."
                    : "An agent can click and type in the page, and cannot run scripts."
                : "An agent can read pages here and cannot touch them.",
        ),
        el(
            "p",
            { class: "muted" },
            "Active consent, below, decides which of those tools an agent gets and whether it must " +
                "ask you before each one. A disabled tool leaves the agent's list entirely, rather " +
                "than being offered and refused.",
        ),
    );
}
