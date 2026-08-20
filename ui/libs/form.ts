// The schema already describes every input, so forms are produced, never written by hand. A new
// configuration field on a backend is a new schema property and nothing else - no HTML appears.

import { el, fill } from "./dom.ts";
import type { Mcp, Schema, Tool } from "./mcp.ts";

export function toolForm(mcp: Mcp, tool: Tool): HTMLElement {
    const answer = el("p", { class: "answer" });
    const properties = Object.entries(tool.inputSchema?.properties ?? {});
    const required = new Set(tool.inputSchema?.required ?? []);

    const form = el(
        "form",
        {
            onsubmit: (event: Event) => {
                event.preventDefault();
                run(mcp, tool, form, answer).catch((e) => say(answer, String(e), true));
            },
        },
        el("h3", {}, tool.name),
        tool.description ? el("p", { class: "muted" }, tool.description) : null,
        ...properties.map(([name, schema]) => field(name, schema, required.has(name))),
        el("button", { type: "submit" }, "Apply"),
        answer,
    );
    return form;
}

function field(name: string, schema: Schema, required: boolean): HTMLElement {
    const label = schema.description ?? name.replace(/_/g, " ");
    return el(
        "label",
        {},
        el("span", {}, label, required ? el("em", { class: "required" }, " required") : null),
        input(name, schema, required),
    );
}

function input(name: string, schema: Schema, required: boolean): HTMLElement {
    if (schema.enum) {
        return el(
            "select",
            { name, ...(required ? { required: true } : {}) },
            ...schema.enum.map((value) => el("option", { value }, value)),
        );
    }
    // Masks secret fields so the page itself never displays a credential. That is the only direction
    // of travel: values go in, and no method ever returns one.
    const type =
        schema.format === "password"
            ? "password"
            : schema.type === "integer" || schema.type === "number"
              ? "number"
              : schema.type === "boolean"
                ? "checkbox"
                : "text";
    return el("input", { name, type, ...(required ? { required: true } : {}) });
}

async function run(mcp: Mcp, tool: Tool, form: HTMLFormElement, answer: HTMLElement) {
    const args: Record<string, unknown> = {};
    for (const [name, schema] of Object.entries(tool.inputSchema?.properties ?? {})) {
        const control = form.elements.namedItem(name) as HTMLInputElement | null;
        if (!control) continue;
        if (control.type === "checkbox") args[name] = control.checked;
        else if (control.value === "") continue;
        else if (schema.type === "integer" || schema.type === "number") args[name] = Number(control.value);
        else args[name] = control.value;
    }
    const { text, failed } = await mcp.call(tool.name, args);
    say(answer, text, failed);
}

function say(answer: HTMLElement, text: string, failed: boolean) {
    answer.classList.toggle("failed", failed);
    fill(answer, text);
}
