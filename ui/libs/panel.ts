// A panel over a list of records the status reports: one picker, the form that applies to what is
// picked, and a button for each other action.
//
// The library does not know which tool adds an account or a provider, and it does not guess. A page
// says so, in a `Records`, and this draws it. That keeps the wording of a backend's tools in that
// backend's page, where it can change without the library knowing, and keeps the drawing in one
// place, because every backend with a list of things a person keeps wants the same panel.

import { STATUS } from "./card.ts";
import { el, fill, label } from "./dom.ts";
import { type Under, toolForm } from "./form.ts";
import { Mcp, type Tool } from "./mcp.ts";

/** What one panel is made of. Every tool named here is one the page owns; see `page()`'s `own`. */
export interface Records {
    /** The heading, such as "Accounts". */
    title: string;
    /** The status field holding the records, such as `accounts`. */
    list: string;
    /** The argument that names one record, such as `account`. Each record carries it as a field. */
    key: string;
    /** Which record field to show in the picker. `name` by default, then the key itself. */
    shows?: string;
    /** The tool that adds one, behind the picker's first entry. Leave it out for a fixed set. */
    add?: string;
    /**
     * Open on that "New" entry rather than on the first record. Off by default, because a panel
     * over things a person keeps is usually opened to read or change one of them, and the add form
     * unfolds itself over the page for a record nobody asked to make. Set it where adding is what
     * a person came to do.
     */
    startsNew?: boolean;
    /** The tool that changes the picked one. Its form is filled from the record. */
    update?: string;
    /** A tool for the picked record, as a button beside the picker. */
    actions?: string[];
    /**
     * The tool that resets the picked record to its shipped default, run from a button beside the
     * update form's own submit button rather than up with `actions` - it is another ending for that
     * form, not an act on the whole record the way Remove is.
     */
    reset?: string;
    /** The update form hides a field the picked record does not carry; see `Under.sparse`. */
    sparse?: boolean;
    /** A record field shown as a one-line caption under the picker, such as what a kind takes. */
    hint?: string;
}

/** Draw one panel. `tools` is the door's listing, and `status` what `mcp://status` reported. */
export function recordPanel(
    mcp: Mcp,
    status: Record<string, unknown>,
    tools: Tool[],
    spec: Records,
): HTMLElement {
    const NEW = "";
    const named = (name?: string) => tools.find((tool) => tool.name === name);
    const records = () => (status[spec.list] as Record<string, unknown>[] | undefined) ?? [];
    const shown = (record: Record<string, unknown>) =>
        String(record[spec.shows ?? "name"] ?? record[spec.key]);

    const select = el("select", { class: "picker" });
    const picked = (): Record<string, unknown> =>
        records().find((record) => String(record[spec.key]) === select.value) ?? {};
    const options = () => {
        const was = select.value;
        const list = records();
        // Before the first fill, the select has no options and `was` is only ever "". Starting
        // there on the first record rather than "New" means opening the page shows what is already
        // set up, unless the panel asked for "New"; either way it is the first draw that decides,
        // so a person's own pick survives every later redraw.
        const first = select.options.length === 0;
        const start =
            first && list.length && !spec.startsNew ? String(list[0][spec.key]) : was;
        fill(
            select,
            spec.add ? el("option", { value: NEW, selected: start === NEW }, `New ${spec.key}`) : null,
            ...list.map((record) =>
                el(
                    "option",
                    { value: String(record[spec.key]), selected: String(record[spec.key]) === start },
                    shown(record),
                ),
            ),
        );
    };
    options();

    const answer = el("p", { class: "answer" });
    // A person just asked for this, unlike the push below, which may be about a record nobody here
    // is looking at - so this always re-reads and always redraws, never holding back for an edit in
    // progress the way the push does.
    const refresh = () => {
        mcp.resource(STATUS)
            .then((latest) => {
                status[spec.list] = latest?.[spec.list] ?? [];
                select.dispatchEvent(new Event("change"));
            })
            .catch((e) => console.error(`${spec.list}: could not re-read after a change:`, e));
    };
    const under: Under = {
        key: spec.key,
        select,
        record: picked,
        answer,
        sparse: spec.sparse,
        refresh,
    };

    // What the picked record means, such as what a kind takes, right under the picker.
    const hint = spec.hint ? el("p", { class: "hint" }) : null;
    const showHint = () => {
        if (hint) fill(hint, String(picked()[spec.hint!] ?? ""));
    };
    select.addEventListener("change", showHint);
    showHint();

    const add = named(spec.add);
    const update = named(spec.update);
    const reset = named(spec.reset);
    const adding = add ? toolForm(mcp, add, status, "open", undefined, `Add ${spec.key}`) : null;
    const editing = update
        ? toolForm(
              mcp,
              update,
              status,
              "open",
              under,
              "Save changes",
              reset ? { tool: reset, label: capital(reset.name.split("_")[0]) } : undefined,
          )
        : null;
    const buttons = el(
        "div",
        { class: "actions" },
        ...(spec.actions ?? [])
            .map((name) => named(name))
            .filter((tool): tool is Tool => tool !== undefined)
            .map((tool) =>
                toolForm(mcp, tool, status, "button", under, capital(tool.name.split("_")[0])),
            ),
    );

    // With the first entry picked there is no record to act on, so the buttons are greyed out rather
    // than gone: the row keeps its shape, and what they would do stays visible.
    const show = () => {
        const fresh = select.value === NEW;
        if (adding) adding.hidden = !fresh;
        if (editing) editing.hidden = fresh;
        buttons.querySelectorAll("button").forEach((button) => (button.disabled = fresh));
    };
    select.addEventListener("change", show);
    show();

    const panel = el(
        "section",
        { class: "card" },
        el("h2", {}, spec.title),
        el("div", { class: "pick" }, select, buttons),
        hint,
        answer,
        adding,
        editing,
    );

    // A record added or removed shows up in the picker on the daemon's push. The picked one stays
    // picked, and a form being edited is left alone. A record that is gone leaves the picker on its
    // first entry, and the forms follow as if a person had picked that.
    mcp.watch(STATUS, () => {
        mcp.resource(STATUS)
            .then((latest) => {
                status[spec.list] = latest?.[spec.list] ?? [];
                const was = select.value;
                options();
                if (select.value !== was) select.dispatchEvent(new Event("change"));
            })
            .catch((e) => console.error(`${spec.list}: the panel stopped following the daemon:`, e));
    }).catch((e) => console.error(`${spec.list}: the panel could not subscribe:`, e));
    return panel;
}

/** Every tool a panel names, which is what `page()` takes as `own`. */
export function owned(...specs: Records[]): string[] {
    return specs.flatMap((spec) =>
        [spec.add, spec.update, spec.reset, ...(spec.actions ?? [])].filter(
            (name): name is string => !!name,
        ),
    );
}

function capital(word: string): string {
    return word.charAt(0).toUpperCase() + label(word.slice(1));
}
