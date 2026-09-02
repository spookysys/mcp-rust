// The whole page for the caldav backend, and the whole file.
//
// `page()` gives the status card and one form per tool on the admin door: set the server, set the
// password, test the connection, the consent switches, offer the task tools, and forget the account,
// so the forms it builds are the whole of what a person configures here. The consent switches stand
// open: which tools an agent gets is a decision a person should see without opening a fold.
//
// There is no view of the calendars themselves. Reading one is a request to the server, and a page
// that fetched them on load would hang whenever the server was unreachable. The `test_connection` form
// is the deliberate place where a person asks for that round trip.

import { page } from "../libs/page.ts";

page("caldav", "Calendar", { open: ["offer_tools"] });
