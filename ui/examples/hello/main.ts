// The whole page for the hello backend, and the whole file.
//
// `page()` gives the status card and one form per tool on the admin door, each form built from that
// tool's JSON Schema. hello declares no resource, template, or prompt, and overrides no status field, so
// there is nothing a form cannot express and no callback to pass. This is the proof that a backend which
// ships no view code of its own still gets a usable page.
//
// Copy `examples/demo/main.ts` instead when you need a view a form cannot give you.

import { page } from "../../libs/page.ts";

page("hello", "Hello");
