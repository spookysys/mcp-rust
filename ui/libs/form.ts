// Build a form from a tool's JSON Schema. A new configuration field on a backend is a new schema
// property and nothing else, so no HTML is written by hand.
//
// The form starts at the truth and sends what changed. A field starts at `preset[name]`, which the
// page takes from the status card's field of the same name, then at the schema's `default`, then
// empty. On Apply, a field goes to the tool when its value differs from where it started, or when the
// schema requires it. So an untouched box sends nothing, whatever kind of box it is, and a tool that
// reads absence as "keep" or as its default gets exactly that. A prefilled box that was emptied sends
// the empty value, which is how a setting is cleared.

import { el, fill, label } from "./dom.ts";
import type { Mcp, Schema, Tool } from "./mcp.ts";

export function toolForm(mcp: Mcp, tool: Tool, preset: Record<string, unknown> = {}): HTMLElement {
    const answer = el("p", { class: "answer" });
    const required = new Set(tool.inputSchema?.required ?? []);
    // The daemon sends the properties in name order, so the schema cannot say which come first. The
    // required ones do: they are the fields a person cannot skip.
    const properties = Object.entries(tool.inputSchema?.properties ?? {}).sort(
        ([a], [b]) => Number(required.has(b)) - Number(required.has(a)),
    );
    const initial = Object.fromEntries(
        properties.map(([name, schema]) => [name, start(schema, preset[name])]),
    );

    const form = el(
        "form",
        {
            class: "card",
            onsubmit: (event: Event) => {
                event.preventDefault();
                const current = Object.fromEntries(
                    properties.map(([name, schema]) => [
                        name,
                        read(schema, form.elements.namedItem(name) as HTMLInputElement | null),
                    ]),
                );
                const args = changes(Object.fromEntries(properties), required, initial, current);
                mcp.call(tool.name, args)
                    .then(({ text, failed }) => say(answer, text, failed))
                    .catch((e) => say(answer, String(e), true));
            },
        },
        el("h3", {}, tool.title ?? tool.name),
        tool.description ? el("p", { class: "hint" }, tool.description) : null,
        ...properties.map(([name, schema]) => field(name, schema, required.has(name), initial[name])),
        el("button", { type: "submit", class: "primary" }, properties.length ? "Apply" : "Run"),
        answer,
    );
    return form;
}

/** Where a field starts: the preset, then the schema's default, then nothing. A checkbox is never nothing. */
function start(schema: Schema, preset: unknown): unknown {
    const value = preset ?? schema.default;
    if (schema.type === "boolean") return value === true;
    return value;
}

/** What a control holds now, as the value the tool would receive. Empty text is nothing. */
function read(schema: Schema, control: HTMLInputElement | null): unknown {
    if (!control) return undefined;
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

/** The key is the label, and the schema's sentence about it goes under the control. */
function field(name: string, schema: Schema, required: boolean, initial: unknown): HTMLElement {
    const hint = schema.description ? el("p", { class: "hint" }, schema.description) : null;
    if (schema.type === "boolean") {
        return el(
            "div",
            { class: "field" },
            el(
                "label",
                { class: "check" },
                el("input", { name, type: "checkbox", checked: initial === true }),
                el("span", {}, label(name)),
            ),
            hint,
        );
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
    if (schema.enum) {
        return el(
            "select",
            { name, required },
            ...schema.enum.map((value) => el("option", { value, selected: value === initial }, value)),
        );
    }
    // A list of strings is one box, split on commas when sent. The lists here are short: a few
    // addresses, a few domains.
    if (schema.type === "array") {
        const value = Array.isArray(initial) ? initial.join(", ") : "";
        return el("input", { name, type: "text", required, value });
    }
    // A `format: "password"` field is masked, so the page never shows a secret. Values only go in; no
    // method ever returns one.
    const type =
        schema.format === "password"
            ? "password"
            : schema.type === "integer" || schema.type === "number"
              ? "number"
              : "text";
    return el("input", { name, type, required, value: initial == null ? "" : String(initial) });
}

/**
 * Show a tool's answer. Every tool here answers in JSON or in one sentence; an object becomes one row
 * per field, and anything else is shown as it came.
 */
function say(answer: HTMLElement, text: string, failed: boolean): void {
    answer.classList.toggle("failed", failed);
    fill(answer, ...view(text));
}

function view(text: string): (Node | string)[] {
    let parsed: unknown;
    try {
        parsed = JSON.parse(text);
    } catch {
        return [text];
    }
    if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) return [text];
    return [
        el(
            "dl",
            {},
            ...Object.entries(parsed).flatMap(([key, value]) => [
                el("dt", {}, label(key)),
                el("dd", {}, plain(value)),
            ]),
        ),
    ];
}

function plain(value: unknown): string {
    if (Array.isArray(value) && value.every((item) => typeof item !== "object")) return value.join(", ");
    return typeof value === "object" && value !== null ? JSON.stringify(value) : String(value);
}
