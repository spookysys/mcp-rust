// The History page: the free page replaced by three panels, which are in `panel.ts`.
//
// Every backend's page is one `page()` call, and this one is that call plus the one thing it needs
// from the other door. The panels are elsewhere because a page boots as soon as the browser loads it,
// and a file that boots cannot be imported by a test; the decisions they make are what a test proves.
//
// The page holds two connections, because the two things it does belong to two doors. The settings
// are the admin door's, and `refresh` is the reading door's: filling the index is the work of
// searching, not a setting, and an agent with no admin door still needs it. `libs/doors.ts` opens
// each door the same way.

import { el } from "../libs/dom.ts";
import { Mcp } from "../libs/mcp.ts";
import { type Page, page } from "../libs/page.ts";
import { openDoor } from "../libs/transport.ts";

import { ARCHIVE, archivePanel, clientsPanel, indexPanel } from "./panel.ts";

/** The tools this page draws itself, so the library does not draw them again. */
const OWN = ["detect", "set_client", "forget_index", "who", ...ARCHIVE];

page("history", "Chat history", {
    own: OWN,
    view: async ({ mcp, status, tools }: Page) =>
        el(
            "div",
            {},
            clientsPanel(mcp, status),
            indexPanel(mcp, await readingDoor(), status),
            archivePanel(mcp, tools, status),
        ),
});

/** The other door, where `refresh` is: one daemon serves both, so a connection to each. */
async function readingDoor(): Promise<Mcp> {
    return Mcp.open(await openDoor("history", ""));
}
