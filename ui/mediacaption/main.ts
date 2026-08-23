// The whole page for the mediacaption backend, and the whole file.
//
// `page()` builds everything from what the daemon says: the status card, a panel each for the
// providers, the kinds, and the slots the card lists, the Work and Logging cards from the grouped
// tools, and the doors at the foot. The prompt field declares `format: "multiline"`, so its box is
// a textarea; nothing else here needs a view a form cannot give.

import { page } from "../libs/page.ts";

page("mediacaption", "Media captions");
