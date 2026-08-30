// The Drive page: the free page, plus the few sentences a form cannot say.
//
// The setting up is three steps and they are on the card, not in an essay. The daemon does the part
// that used to be prose: `set_service_account` with nothing filled in finds the key file the console
// has just downloaded, stores it, and deletes the file. So the page has to say what a service account
// is, where to make one, and what to share with it - and then stop.

import { el } from "../libs/dom.ts";
import { type Page, page } from "../libs/page.ts";

page("gdrive", "Drive", {
    view: ({ status }: Page) => setting_up(status.configured === true),
});

/** A link that opens in its own tab. */
const link = (href: string, text: string) =>
    el("a", { href, target: "_blank", rel: "noreferrer" }, text);

/** What to do, in three steps. Open until it is done, folded after. */
function setting_up(configured: boolean): HTMLElement {
    const fold = el(
        "details",
        { class: "part" },
        el("summary", {}, "Setting this up"),
        el(
            "p",
            {},
            "This daemon acts as a service account: not a person, with nothing that expires, " +
                "reaching only what you share with its address.",
        ),
        el(
            "ol",
            {},
            el(
                "li",
                {},
                "In ",
                link(
                    "https://console.cloud.google.com/iam-admin/serviceaccounts",
                    "the Google Cloud console",
                ),
                ", press Create service account. A name is all it needs. Then open it, go to Keys, " +
                    "and add a JSON key. A file downloads.",
            ),
            el(
                "li",
                {},
                "Press Use a service account below, with the box left empty. The key that just " +
                    "downloaded is found and stored, and the file is deleted.",
            ),
            el(
                "li",
                {},
                "In ",
                link("https://drive.google.com", "Google Drive"),
                ", share the folders you want reached with the account's address, which the card " +
                    "above shows once the key is in.",
            ),
        ),
        el(
            "p",
            { class: "muted" },
            "It can read what you share and change it too. Which of those an agent may do is yours " +
                "to set under Active consent below; moving, renaming and binning start switched " +
                "off. Nothing here shares a file with anyone or deletes one for good. The key lives " +
                "in the login keyring and nothing reads it back out.",
        ),
    );
    fold.open = !configured;
    return fold;
}
