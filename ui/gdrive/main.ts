// The Drive page: the free page, plus the one thing a form cannot give a person here.
//
// `page()` builds a form for each of the four admin tools, and those forms are the whole of the
// setting up. What they cannot say is where the four values come from, and that is a walk through
// Google's console that a person does once and then forgets. So the steps are on the page, open until
// the account works and folded away after that.

import { el } from "../libs/dom.ts";
import { type Page, page } from "../libs/page.ts";

/** The two scopes this daemon needs, and the whole of what it can reach. */
const SCOPES = [
    "https://www.googleapis.com/auth/drive.readonly",
    "https://www.googleapis.com/auth/spreadsheets",
];

page("gdrive", "Drive", {
    view: ({ status }: Page) => authorising(status.configured === true),
});

/**
 * How to get the four values the forms below ask for.
 *
 * Open until the account is set up, folded once it is: a person who has done this does not need to
 * scroll past it every time they open the page, and a person who has not needs it first.
 */
function authorising(configured: boolean): HTMLElement {
    const fold = el(
        "details",
        { class: "part" },
        el("summary", {}, "How to authorise this daemon"),
        el(
            "p",
            {},
            "Google will not hand out a token to a program it has never heard of, so this is two " +
                "things: an OAuth client, which says who is asking, and a refresh token, which says " +
                "whose files. You do it once.",
        ),
        el(
            "ol",
            {},
            el(
                "li",
                {},
                "In the Google Cloud console, pick a project and switch on the Google Drive API " +
                    "and the Google Sheets API.",
            ),
            el(
                "li",
                {},
                "Under Credentials, make an OAuth client of type Web application, and add " +
                    "https://developers.google.com/oauthplayground as an authorised redirect URI. " +
                    "Web application rather than Desktop: the desktop flow wants a browser redirect " +
                    "back to this machine, and this daemon runs no web server to catch one.",
            ),
            el("li", {}, "Paste its client id and secret into Set the OAuth client, below."),
            el(
                "li",
                {},
                "Open the OAuth Playground. In its settings tick Use your own OAuth credentials " +
                    "and paste the same id and secret. Ask for these two scopes: " +
                    SCOPES.join(" and ") +
                    ". Allow it, then exchange the code for tokens and copy the refresh token.",
            ),
            el(
                "li",
                {},
                "Put your Google address and that refresh token into Set the account, then press " +
                    "Test the connection.",
            ),
        ),
        el(
            "p",
            { class: "muted" },
            "Those two scopes let this daemon read anything on your Drive and read and write your " +
                "spreadsheets. It has no tool that deletes a file, shares one, or sends anything. " +
                "Both secrets go into the login keyring, and nothing here ever reads one back out.",
        ),
    );
    fold.open = !configured;
    return fold;
}
