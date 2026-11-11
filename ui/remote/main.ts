// The whole page for the remote backend.
//
// `page()` gives the status card, with each server and whether a token is held, and one form per
// tool on the admin door, each built from that tool's JSON Schema. The forms cover every setting
// here: add or remove a server, set its headers, test it, and sign in or out.
//
// Copy `examples/demo/main.ts` instead when you need a view a form cannot give you.

import { page } from "../libs/page.ts";

page("remote", "Remote MCP");
