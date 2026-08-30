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
 * The two ways to give this daemon access, and what each costs to keep working.
 *
 * Open until something is set up, folded once it is. A person who has done this does not need to
 * scroll past it every time, and a person who has not needs it first.
 */
function authorising(configured: boolean): HTMLElement {
    const fold = el(
        "details",
        { class: "part" },
        el("summary", {}, "How to give this daemon access"),
        el(
            "p",
            {},
            "There are two ways, and they are not the same bargain. Pick the first unless you have " +
                "a reason not to.",
        ),

        el("h3", {}, "A service account - nothing expires"),
        el(
            "p",
            {},
            "A service account is not a person. It has no consent screen, no token to renew, and it " +
                "reaches only what you share with its address. That last part is a feature: an agent " +
                "gets at the folders you chose and nothing else.",
        ),
        el(
            "ol",
            {},
            el(
                "li",
                {},
                "In the Google Cloud console, under IAM and admin, make a service account, then " +
                    "add a key to it and choose JSON. A file downloads.",
            ),
            el("li", {}, "Paste the whole contents of that file into Use a service account, below."),
            el(
                "li",
                {},
                "In Google Drive, share the folders and files you want reached with the service " +
                    "account's address, exactly as you would share them with a person.",
            ),
            el("li", {}, "Press Test the connection."),
        ),

        el("h3", {}, "Your own account - reaches everything, expires weekly"),
        el(
            "p",
            {},
            "This reads all of your Drive. The catch is Google's: a Drive scope is what they call " +
                "restricted, so while the app sits in Testing the refresh token stops working after " +
                "seven days. Moving the app to production needs verification and a security review, " +
                "which is a great deal to ask for a daemon on one laptop.",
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
                    "https://developers.google.com/oauthplayground as an authorised redirect URI.",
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
            "Either way this daemon can read what it reaches and write spreadsheet cells. It has no " +
                "tool that deletes a file, shares one, or sends anything. Every secret goes into the " +
                "login keyring, and nothing here ever reads one back out. If both are set up, the " +
                "service account is the one used.",
        ),
    );
    fold.open = !configured;
    return fold;
}
