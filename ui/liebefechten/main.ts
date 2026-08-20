// This lone call is the entire view, on purpose: status plus a form per tool on the admin door, all
// generated, so a backend that ships no UI of its own still presents a usable page.

import { page } from "../libs/page.ts";

page("liebefechten", "Liebefechten");
