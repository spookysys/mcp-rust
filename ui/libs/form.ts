// Build a form from a tool's JSON Schema. A new configuration field on a backend is a new schema
// property and nothing else, so no HTML is written by hand.
//
// The form starts at the truth and sends what changed. A field starts at `preset[name]`, which the
// page takes from the status card's field of the same name, then at the schema's `default`, then
// empty. On Apply, a field goes to the tool when its value differs from where it started, or when the
// schema requires it. So an untouched box sends nothing, whatever kind of box it is, and a tool that
// reads absence as "keep" or as its default gets exactly that. A prefilled box that was emptied sends
// the empty value, which is how a setting is cleared.

import { el, fill, label, view } from "./dom.ts";
import type { Mcp, Schema, Tool } from "./mcp.ts";

/** A record picked on the panel a form sits in, which fills the form's `key` argument. */
export interface Under {
    /** The argument the picked record fills, such as `account`. */
    key: string;
    select: HTMLSelectElement;
    /** The record picked right now. */
    record: () => Record<string, unknown>;
    /** The one line under the panel's buttons where a button's answer goes. */
    answer: HTMLElement;
    /**
     * The picked records do not all have the same fields, such as one kind's settings against
     * another's: a field absent from the picked record does not apply to it, and is left out of the
     * form. Off by default, because most panels report every field on every record, set or not - an
     * account with no `sent_folder` still has one to fill in, and hiding it would make that
     * permanent. A required field and a password always show, since their absence never means that.
     */
    sparse?: boolean;
    /**
     * Re-read the picked record after one of its own tools succeeds, such as `reset_kind` handing a
     * kind back its shipped settings. A kind picked before and after a reset is the same kind, so the
     * picker never fires its own `change`, and without this the form would go on showing what a
     * person typed rather than what the reset just put there.
     */
    refresh?: () => void;
}

/** How a tool is shown: folded under its title, open as the panel's own form, or as one button. */
export type Shape = "folded" | "open" | "button";

/**
 * One tool as a form. `status` is what the card reports, and a field starts at its field of the same
 * name. Under a picker, the picker's argument is not a field: it is read from the picker on submit,
 * and the other fields start from the picked record, again on every pick. `label` is the button's
 * text when the tool's title would read wrong on a button.
 *
 * `also`, on a folded or open form, is a second tool with no field of its own beyond the picker's
 * argument, run from a plain button beside the first - `reset_kind` beside `update_kind`'s Apply,
 * because resetting is another ending for that same form, not an act on the whole record the way a
 * panel's own action buttons are.
 */
export function toolForm(
    mcp: Mcp,
    tool: Tool,
    status: Record<string, unknown> = {},
    shape: Shape = "folded",
    under?: Under,
    label?: string,
    also?: { tool: Tool; label: string },
): HTMLElement {
    // A button under a panel answers on the panel's line, so the buttons' row keeps its shape.
    const answer = shape === "button" && under ? under.answer : el("p", { class: "answer" });
    const required = new Set(tool.inputSchema?.required ?? []);
    const all = Object.entries(tool.inputSchema?.properties ?? {}).filter(([name]) => name !== under?.key);

    // A button sits in a row of other buttons, so its field is the bare control with no label or
    // hint: the button's own title carries those, and the row stays one line tall.
    const compact = shape === "button";
    const fields = el("div", compact ? { class: "inline" } : {});
    let initial: Record<string, unknown> = {};
    // Recomputed on every pick, because `sparse` makes which fields apply depend on the record.
    let properties: [string, Schema][] = [];
    let schemas: Record<string, Schema> = {};
    const render = () => {
        const preset = { ...status, ...under?.record() };
        // A schema arrives in name order, so it cannot say which field comes first on its own. The
        // required ones do, because a person cannot skip them; a field's own `order` decides the
        // rest where a backend cared to say.
        properties = all
            .filter(
                ([name, schema]) =>
                    !under?.sparse ||
                    required.has(name) ||
                    schema.format === "password" ||
                    name in preset,
            )
            .sort(
                ([a, one], [b, two]) =>
                    Number(required.has(b)) - Number(required.has(a)) ||
                    (one.order ?? 0) - (two.order ?? 0),
            );
        schemas = Object.fromEntries(properties);
        initial = Object.fromEntries(
            properties.map(([name, schema]) => [name, start(schema, preset[name])]),
        );
        fill(
            fields,
            ...properties.map(([name, schema]) =>
                compact
                    ? input(name, schema, required.has(name), initial[name])
                    : field(name, schema, required.has(name), initial[name]),
            ),
        );
    };
    render();
    under?.select.addEventListener("change", render);

    const title = tool.title ?? tool.name;
    // A button already carries a short verb ("Reset"), and the running text is that same verb
    // happening now ("Resetting..."), not the full title with its ending cut off ("Reset a
    // kind..."). A folded or open form with no button `label` falls back to the title, which is
    // already a phrase and reads fine as one, so only a bare one-word label is turned into one.
    const base = label ?? title;
    const busy = /^\S+$/.test(base) ? progressing(base) : base;
    const form = el("form", {
        onsubmit: (event: Event) => {
            event.preventDefault();
            const current = Object.fromEntries(
                properties.map(([name, schema]) => [
                    name,
                    read(schema, form.elements.namedItem(name) as HTMLInputElement | null),
                ]),
            );
            const args = changes(schemas, required, initial, current);
            if (under) args[under.key] = under.select.value;
            // A call to a mail or calendar server can take seconds. The button goes grey and the
            // answer line says what is running, so a second click is neither possible nor needed.
            const button = form.querySelector("button[type=submit]") as HTMLButtonElement | null;
            if (button) button.disabled = true;
            say(answer, `${busy}...`, false, true);
            mcp.call(tool.name, args)
                .then(({ text, failed }) => {
                    say(answer, text, failed);
                    // The picked record is the same record before and after, such as a kind before
                    // and after `reset_kind`, so the picker fires no `change` of its own. Without
                    // this the form would go on showing what a person typed, not what just landed.
                    if (!failed) under?.refresh?.();
                })
                .catch((e) => say(answer, String(e), true))
                .finally(() => {
                    if (button) button.disabled = false;
                });
        },
    });

    if (shape === "button") {
        const button = el("button", { type: "submit" }, base);
        // A button that destroys something asks with a second click. The first changes the words, the
        // second submits and puts them back, and a click anywhere else puts them back too.
        if (tool.annotations?.destructiveHint) {
            let armed = false;
            const disarm = () => {
                armed = false;
                button.classList.remove("danger");
                fill(button, base);
                document.removeEventListener("click", away);
            };
            const away = (event: Event) => {
                if (event.target !== button) disarm();
            };
            button.addEventListener("click", (event) => {
                if (armed) {
                    disarm();
                    return;
                }
                event.preventDefault();
                armed = true;
                button.classList.add("danger");
                fill(button, `${base}?`);
                setTimeout(() => document.addEventListener("click", away), 0);
            });
        }
        fill(form, properties.length ? fields : null, button, under ? null : answer);
        return el("div", { class: "action", title: tool.description ?? "" }, form);
    }
    const secondary = also
        ? el("button", {
              type: "button",
              onclick: () => {
                  const args = under ? { [under.key]: under.select.value } : {};
                  say(answer, `${progressing(also.label)}...`, false, true);
                  mcp.call(also.tool.name, args)
                      .then(({ text, failed }) => {
                          say(answer, text, failed);
                          if (!failed) under?.refresh?.();
                      })
                      .catch((e) => say(answer, String(e), true));
              },
          }, also.label)
        : null;
    fill(
        form,
        tool.description ? el("p", { class: "hint" }, tool.description) : null,
        fields,
        el(
            "div",
            { class: "row" },
            el(
                "button",
                { type: "submit", class: "primary" },
                label ?? (properties.length ? "Apply" : "Run"),
            ),
            secondary,
        ),
        answer,
    );
    if (shape === "open") return form;
    return el("details", { class: "tool" }, el("summary", {}, title), form);
}

/**
 * Where a field starts: the preset, then the schema's default, then nothing. A checkbox is never
 * nothing. A password box is always nothing: what a record reports under `password` is whether one is
 * stored, never the password.
 */
function start(schema: Schema, preset: unknown): unknown {
    if (schema.format === "password") return undefined;
    const value = preset ?? schema.default;
    if (schema.type === "boolean") return value === true;
    return value;
}

/** What a control holds now, as the value the tool would receive. Empty text is nothing. */
function read(schema: Schema, control: HTMLInputElement | null): unknown {
    if (!control) return undefined;
    // A multi-select answers with everything picked, and nothing picked is nothing to send.
    if (control instanceof HTMLSelectElement && control.multiple) {
        const picked = Array.from(control.selectedOptions, (option) => option.value);
        return picked.length ? picked : undefined;
    }
    if (control.type === "checkbox") return control.checked;
    const text = control.value.trim();
    if (text === "") return undefined;
    if (schema.type === "integer" || schema.type === "number") return Number(text);
    if (schema.type === "array") return text.split(",").map((s) => s.trim()).filter(Boolean);
    return text;
}

/**
 * The arguments to send: every required field, and every field whose value differs from where it
 * started. A field that was emptied sends the empty value of its kind, which is how a setting is
 * cleared; a number has no empty value and is left out.
 */
export function changes(
    properties: Record<string, Schema>,
    required: Set<string>,
    initial: Record<string, unknown>,
    current: Record<string, unknown>,
): Record<string, unknown> {
    const args: Record<string, unknown> = {};
    for (const [name, schema] of Object.entries(properties)) {
        const now = current[name];
        if (!required.has(name) && same(initial[name], now)) continue;
        if (now !== undefined) args[name] = now;
        else if (schema.type === "array") args[name] = [];
        else if (schema.type !== "integer" && schema.type !== "number") args[name] = "";
    }
    return args;
}

function same(a: unknown, b: unknown): boolean {
    if (Array.isArray(a) && Array.isArray(b)) return a.length === b.length && a.every((x, i) => x === b[i]);
    return (a ?? undefined) === (b ?? undefined);
}

/**
 * A checkbox with the key beside it. A boolean carries its name in the control itself, because a
 * lone box says nothing about what ticking it does - which is also why `input` refuses one: on a
 * button's line there is no label anywhere else to carry it.
 */
function check(name: string, initial: unknown): HTMLElement {
    return el(
        "label",
        { class: "check" },
        el("input", { name, type: "checkbox", checked: initial === true }),
        el("span", {}, label(name)),
    );
}

/** The key is the label, and the schema's sentence about it goes under the control. */
function field(name: string, schema: Schema, required: boolean, initial: unknown): HTMLElement {
    const hint = schema.description ? el("p", { class: "hint" }, schema.description) : null;
    if (schema.type === "boolean") {
        return el("div", { class: "field" }, check(name, initial), hint);
    }
    return el(
        "label",
        { class: "field" },
        el("span", {}, label(name), required ? el("em", { class: "required" }, " *") : null),
        input(name, schema, required, initial),
        hint,
    );
}

function input(name: string, schema: Schema, required: boolean, initial: unknown): HTMLElement {
    // A boolean is a checkbox, never a box holding the word "false", which is what the fall-through
    // below would otherwise make of it.
    if (schema.type === "boolean") {
        return check(name, initial);
    }
    if (schema.enum) {
        return el(
            "select",
            { name, required },
            ...schema.enum.map((value) => el("option", { value, selected: value === initial }, value)),
        );
    }
    // `oneOf` with consts is a choice too, and each choice may carry the name a person reads.
    //
    // The empty option is offered only when the field has no value yet, and then it says so. A field
    // that already holds one has nothing to be emptied to: every position is a real answer, and
    // picking the blank would send "" and be refused by the backend as not a position. It read as a
    // fourth choice with no name, which is exactly what it must not be.
    if (schema.oneOf?.every((choice) => choice.const !== undefined)) {
        return el(
            "select",
            { name, required },
            required || initial !== undefined ? null : el("option", { value: "" }, "(not set)"),
            ...schema.oneOf.map((choice) =>
                el(
                    "option",
                    { value: choice.const, selected: choice.const === initial },
                    choice.title ?? choice.const,
                ),
            ),
        );
    }
    if (schema.type === "array") {
        // A list whose items name a fixed set is a box you pick from, which is also how a person
        // reads what is on the list today. The backend builds that set when it lists the tool.
        const choices = schema.items?.enum;
        if (choices) {
            const chosen = new Set(Array.isArray(initial) ? initial.map(String) : []);
            return el(
                "select",
                { name, required, multiple: true, size: Math.min(Math.max(choices.length, 2), 8) },
                ...choices.map((value) =>
                    el("option", { value, selected: chosen.has(value) }, value),
                ),
            );
        }
        // Otherwise one box, split on commas when sent. The lists here are short: a few addresses.
        const value = Array.isArray(initial) ? initial.join(", ") : "";
        return el("input", { name, type: "text", required, value });
    }
    // A `format: "password"` field is masked, with an eye to unmask what was typed. Values only go
    // in; no method ever returns one, so the box is always empty to begin with.
    if (schema.format === "password") {
        const box = el("input", { name, type: "password", required, autocomplete: "new-password" });
        const eye = el("button", { type: "button", class: "eye", "aria-label": "Show the password" });
        eye.innerHTML = EYE;
        eye.addEventListener("click", () => {
            const shown = box.type === "password";
            box.type = shown ? "text" : "password";
            eye.innerHTML = shown ? EYE_OFF : EYE;
            eye.setAttribute("aria-label", shown ? "Hide the password" : "Show the password");
        });
        return el("span", { class: "secret" }, box, eye);
    }
    // A `format: "multiline"` field is a textarea: a prompt is a paragraph, not a line.
    if (schema.format === "multiline") {
        const box = el("textarea", { name, required, rows: "6" });
        box.value = initial == null ? "" : String(initial);
        return box;
    }
    const type = schema.type === "integer" || schema.type === "number" ? "number" : "text";
    return el("input", { name, type, required, value: initial == null ? "" : String(initial) });
}

/** An eye, and an eye with a line through it. Drawn in the current colour, so they follow the theme. */
const EYE =
    '<svg viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="currentColor" stroke-width="2" ' +
    'stroke-linecap="round" stroke-linejoin="round"><path d="M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12z"/>' +
    '<circle cx="12" cy="12" r="3"/></svg>';
const EYE_OFF =
    '<svg viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="currentColor" stroke-width="2" ' +
    'stroke-linecap="round" stroke-linejoin="round"><path d="M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12z"/>' +
    '<circle cx="12" cy="12" r="3"/><path d="M4 4l16 16"/></svg>';

/**
 * A bare verb's progress form: "Reset" while it runs is "Resetting". The set of one-word button
 * labels here is small and fixed - the button names on the tools this file draws - so a table
 * beats English's irregular doubling and dropped-e rules; a verb not yet in it falls back to a
 * plain "ing" suffix, wrong for some verbs but never yet asked for one that needs it.
 */
const GERUNDS: Record<string, string> = {
    add: "Adding",
    change: "Changing",
    check: "Checking",
    choose: "Choosing",
    collect: "Collecting",
    forget: "Forgetting",
    remove: "Removing",
    reset: "Resetting",
    run: "Running",
    save: "Saving",
    set: "Setting",
    test: "Testing",
};

function progressing(verb: string): string {
    return GERUNDS[verb.toLowerCase()] ?? `${verb}ing`;
}

/** Show a tool's answer, or that it is still running. Every tool here answers in JSON or in one sentence. */
function say(answer: HTMLElement, text: string, failed: boolean, running = false): void {
    answer.classList.toggle("failed", failed);
    answer.classList.toggle("running", running);
    let parsed: unknown = text;
    try {
        parsed = JSON.parse(text);
    } catch {
        // One sentence, shown as it came.
    }
    fill(answer, view(parsed));
}
