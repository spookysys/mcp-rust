// The Media captions page: the free page, plus a panel for each list of records the status reports.
//
// A provider is added, changed, tested and removed. A kind is changed or reset, and the set of kinds
// is fixed, so that panel has no "New" entry. A slot names which provider and model does the work
// for one kind of media, and is only changed. The library draws all three from these declarations;
// what each tool is called is knowledge that belongs here.
//
// The prompt field of `update_kind` declares `format: "multiline"`, so its box is a textarea. Nothing
// else here needs a view a form cannot give.

import { el } from "../libs/dom.ts";
import { type Page, page } from "../libs/page.ts";
import { type Records, owned, recordPanel } from "../libs/panel.ts";

const PROVIDERS: Records = {
    title: "Providers",
    list: "providers",
    key: "provider",
    shows: "provider",
    add: "add_provider",
    update: "update_provider",
    actions: ["test_provider", "remove_provider"],
    choices: { model: "models" },
};

const KINDS: Records = {
    title: "Kinds",
    list: "kinds",
    key: "kind",
    shows: "kind",
    update: "update_kind",
    actions: ["reset_kind"],
};

const SLOTS: Records = {
    title: "Slots",
    list: "slots",
    key: "slot",
    shows: "slot",
    update: "update_slot",
};

page("mediacaption", "Media captions", {
    own: owned(PROVIDERS, KINDS, SLOTS),
    // Three panels, in one wrapper because a view returns one node.
    view: ({ mcp, status, tools }: Page) =>
        el(
            "div",
            {},
            ...[PROVIDERS, KINDS, SLOTS].map((spec) => recordPanel(mcp, status, tools, spec)),
        ),
});
