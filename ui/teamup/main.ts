// The whole page for the teamup backend.
//
// `page()` gives the status card and one form per tool on the admin door, each form built from that
// tool's JSON Schema: a field for the API key, and one for each calendar key to add. This backend
// declares no resource, template, or prompt of its own, so there is nothing a form cannot express and
// no callback to pass.
//
// Copy `examples/demo/main.ts` instead when you need a view a form cannot give you.

import { page } from "../libs/page.ts";

page("teamup", "Teamup");
