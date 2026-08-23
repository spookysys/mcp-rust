// Build a form from a tool's JSON Schema. A new configuration field on a backend is a new schema
// property and nothing else, so no HTML is written by hand.
//
// The form sends what it shows. A field starts at `preset[name]`, then at the schema's `default`, then
// empty. A checkbox is always sent, because unticked is an answer; a text field left empty is left out,
// because it is not. So a boolean whose tool treats absence as `true` must say `"default": true` in its
// schema, or the form would send `false` for a box nobody touched.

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

    const form = el(
        "form",
        {
            class: "card",
            onsubmit: (event: Event) => {
                event.preventDefault();
                run(mcp, tool, form, answer).catch((e) => say(answer, String(e), true));
            },
        },
        el("h3", {}, tool.title ?? tool.name),
        tool.description ? el("p", { class: "hint" }, tool.description) : null,
        ...properties.map(([name, schema]) =>
            field(name, schema, required.has(name), preset[name] ?? schema.default),
        ),
        el("button", { type: "submit", class: "primary" }, properties.length ? "Apply" : "Run"),
        answer,
    );
    return form;
}

/** The key is the label, and the schema's sentence about it goes under the control. */
function field(name: string, schema: Schema, required: boolean, initial: unknown): HTMLElement {
    const hint = schema.description ? el("p", { class: "hint" }, schema.description) : null;
    if (schema.type === "boolean") {
        return el(
            "label",
            { class: "check" },
            el("input", { name, type: "checkbox", checked: initial === true }),
            el("span", {}, label(name)),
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

async function run(mcp: Mcp, tool: Tool, form: HTMLFormElement, answer: HTMLElement) {
    const args: Record<string, unknown> = {};
    for (const [name, schema] of Object.entries(tool.inputSchema?.properties ?? {})) {
        const control = form.elements.namedItem(name) as HTMLInputElement | null;
        if (!control) continue;
        if (control.type === "checkbox") args[name] = control.checked;
        else if (control.value.trim() === "") continue;
        else if (schema.type === "integer" || schema.type === "number") args[name] = Number(control.value);
        else if (schema.type === "array") args[name] = control.value.split(",").map((s) => s.trim()).filter(Boolean);
        else args[name] = control.value;
    }
    const { text, failed } = await mcp.call(tool.name, args);
    say(answer, text, failed);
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
