// The Drive page: the free page, plus the two sentences a form cannot say.
//
// Setting up is two steps and they are on the card, not in an essay. The daemon does the rest:
// Authorise answers with an address, and it catches Google's reply on a loopback port and stores the
// token itself, so nothing is ever copied by hand.

import { el } from "../libs/dom.ts";
import { type Page, page } from "../libs/page.ts";

page("gdrive", "Drive", {
    view: ({ status }: Page) => setting_up(status.configured === true),
});

/** A link that opens in its own tab. */
const link = (href: string, text: string) =>
    el("a", { href, target: "_blank", rel: "noreferrer" }, text);

/** What to do, in two steps, plus the one thing worth knowing about afterwards. */
function setting_up(configured: boolean): HTMLElement {
    const fold = el(
        "details",
        { class: "part" },
        el("summary", {}, "Setting this up"),
        el(
            "ol",
            {},
            el(
                "li",
                {},
                "In ",
                link(
                    "https://console.cloud.google.com/apis/credentials/oauthclient",
                    "the Google Cloud console",
                ),
                ", make an OAuth client of type Desktop app. Paste its id and secret into Set the " +
                    "OAuth client below. Desktop is what lets the next step work without you " +
                    "configuring a redirect address.",
            ),
            el(
                "li",
                {},
                "Press Authorise, open the address it gives you, and say yes to Google. The token " +
                    "arrives here by itself.",
            ),
        ),
        el(
            "p",
            { class: "muted" },
            "You will have to press Authorise again about once a week. Google expires these tokens " +
                "after seven days unless the app has passed their verification and security review, " +
                "and it refuses to renew one without being asked - that was tested, not assumed. " +
                "There is no setting that removes it.",
        ),
        el(
            "p",
            { class: "muted" },
            "This reads all of your Drive and can change it too. Which of that an agent may do is " +
                "yours to set under Active consent below; moving, renaming and binning start " +
                "switched off. Nothing here shares a file with anyone or deletes one for good. Both " +
                "secrets live in the login keyring and nothing reads them back out.",
        ),
    );
    fold.open = !configured;
    return fold;
}
