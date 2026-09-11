// The Drive page: the free page, with one wizard in front of it.
//
// Setting this up is two steps and then a thing you repeat weekly, and a page that shows all of it at
// once reads as three jobs waiting. So the panel under the status card shows the step you are on and
// nothing else: make the OAuth client, say yes to Google, done. The generic cards keep the rest.
//
// It moves itself along. While the setup is unfinished the panel re-reads the status every couple of
// seconds and redraws when it changes, so pressing Apply or saying yes in the Google tab advances the
// page without anybody reloading it. The polling stops once there is nothing left to wait for.
//
// `own` names the two tools drawn here, so the generic cards do not draw them a second time.

import { STATUS } from "../libs/card.ts";
import { el, fill } from "../libs/dom.ts";
import { toolForm } from "../libs/form.ts";
import type { Mcp, Tool } from "../libs/mcp.ts";
import { type Page, page } from "../libs/page.ts";

const SET_CLIENT = "set_client";
const AUTHORISE = "authorise";
const OFFER = "offer_tools";
/** How often to look, while there is still something to wait for. */
const WATCH = 2000;

page("gdrive", "Drive/Google", {
    // All three are drawn here, so the panels come in the order a person meets them: set it up,
    // decide what an agent may do, and then whatever else there is.
    own: [AUTHORISE, SET_CLIENT, OFFER],
    view: ({ mcp, status, tools }: Page) =>
        el("div", {}, wizard(mcp, status, tools), consent(mcp, status, tools)),
});

/** A link that opens in its own tab. */
const link = (href: string, text: string) =>
    el("a", { href, target: "_blank", rel: "noreferrer" }, text);

/** Where a person is: which step, and whether there is anything left to do. */
function stage(status: Record<string, unknown>): 1 | 2 | 3 {
    if (!status.client_id) return 1;
    return status.authorised === true ? 3 : 2;
}

function wizard(mcp: Mcp, first: Record<string, unknown>, tools: Tool[]): HTMLElement {
    const card = el("section", { class: "card" });

    const draw = (status: Record<string, unknown>) => {
        const at = stage(status);
        fill(
            card,
            el(
                "h2",
                {},
                at === 3 ? "Connected to Google Drive" : `Setting up, step ${at} of 2`,
            ),
            at === 1 ? step_client(mcp, status, tools) : el("p", { class: "muted" }, "1. OAuth client - done"),
            at === 2 ? step_yes(mcp) : null,
            at === 3 ? connected(mcp, status, tools) : null,
        );
    };
    draw(first);

    // Watch until there is nothing left to wait for. The status card has its own subscription; this
    // is a poll because the view is built once and has no way to be told.
    if (stage(first) !== 3) {
        let was = JSON.stringify(first);
        const timer = setInterval(async () => {
            try {
                const now = (await mcp.resource(STATUS)) ?? {};
                const seen = JSON.stringify(now);
                if (seen === was) return;
                was = seen;
                draw(now);
                if (stage(now) === 3) clearInterval(timer);
            } catch {
                // The daemon went away, or the page is closing. Either way, stop looking.
                clearInterval(timer);
            }
        }, WATCH);
    }
    return card;
}

/** What an agent may do, which is a decision rather than a step, so it has a panel of its own. */
function consent(mcp: Mcp, status: Record<string, unknown>, tools: Tool[]): HTMLElement {
    const form = tools.find((tool) => tool.name === OFFER);
    return el(
        "section",
        { class: "card" },
        el("h2", {}, "Active consent"),
        el(
            "p",
            {},
            "Which of the tools that change something an agent is offered, and whether it has to " +
                "ask you first. Reading is always offered; moving, renaming and binning start " +
                "switched off entirely.",
        ),
        // Open, not folded: which tools an agent gets is a decision a person should see at once.
        form ? toolForm(mcp, form, status, "open") : el("p", { class: "muted" }, "The tool is not offered."),
    );
}

/** Step one: the trip to the console, done once. */
function step_client(mcp: Mcp, status: Record<string, unknown>, tools: Tool[]): HTMLElement {
    const form = tools.find((tool) => tool.name === SET_CLIENT);
    return el(
        "div",
        {},
        el(
            "p",
            {},
            "In ",
            link(
                "https://console.cloud.google.com/apis/credentials/oauthclient",
                "the Google Cloud console",
            ),
            ", make an OAuth client of type Desktop app, then put its id and secret here. Desktop is " +
                "what lets the next step work without you configuring a redirect address.",
        ),
        form ? toolForm(mcp, form, status) : el("p", { class: "muted" }, "The tool is not offered."),
    );
}

/** Step two: the yes, which is also what comes back around every week. */
function step_yes(mcp: Mcp, again = false): HTMLElement {
    const said = el("p", { class: "answer" }, "");
    const button = el(
        "button",
        {
            type: "button",
            onclick: async () => {
                button.disabled = true;
                said.classList.remove("failed");
                said.textContent = "Asking Google...";
                try {
                    const { text, failed } = await mcp.call(AUTHORISE, {});
                    if (failed) {
                        said.classList.add("failed");
                        said.textContent = text;
                        return;
                    }
                    // Opened from the click itself, so the browser does not call it a pop-up.
                    // Nothing comes back through this page: the daemon catches Google's answer on
                    // its own loopback port, and the watch above notices.
                    window.open(JSON.parse(text).open as string, "_blank", "noopener");
                    said.textContent = "Say yes in the tab that just opened. This page will follow.";
                } catch (e) {
                    said.classList.add("failed");
                    said.textContent = String(e);
                } finally {
                    button.disabled = false;
                }
            },
        },
        again ? "Authorise again" : "Say yes to Google",
    );
    return el(
        "div",
        {},
        again
            ? null
            : el(
                  "p",
                  {},
                  "Press this and say yes in the tab that opens. The token arrives here by itself; " +
                      "there is nothing to copy.",
              ),
        button,
        said,
    );
}

/** Done, and the two things a person might still want from this panel. */
function connected(mcp: Mcp, status: Record<string, unknown>, tools: Tool[]): HTMLElement {
    return el(
        "div",
        {},
        el(
            "p",
            {},
            "Reading your Drive. Google stops accepting the token seven days after it was issued, " +
                "and refuses to renew one without being asked - that was tested, not assumed. When " +
                "it lapses, press the button.",
        ),
        step_yes(mcp, true),
        el(
            "details",
            { class: "part" },
            el("summary", {}, "Change the OAuth client"),
            step_client(mcp, status, tools),
        ),
    );
}
