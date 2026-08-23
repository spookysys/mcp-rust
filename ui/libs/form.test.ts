// `bun test` runs this. It needs no DOM: `changes` is the one decision the form makes, and it is a
// pure function of the schema, where each field started, and what each field holds now.

import { expect, test } from "bun:test";

import { changes } from "./form.ts";
import type { Schema } from "./mcp.ts";

const SCHEMA: Record<string, Schema> = {
    name: { type: "string" },
    port: { type: "integer" },
    bcc: { type: "array", items: { type: "string" } },
    preview: { type: "boolean", default: true },
    save_to_sent: { type: "boolean" },
    on: { type: "boolean" },
};

test("an untouched form sends only what is required", () => {
    const initial = { name: "Work", port: 993, bcc: ["a@x"], preview: true, save_to_sent: true, on: true };
    expect(changes(SCHEMA, new Set(), initial, { ...initial })).toEqual({});
    expect(changes(SCHEMA, new Set(["on"]), initial, { ...initial })).toEqual({ on: true });
});

test("an untouched checkbox is not sent, so absence keeps the tool's own default", () => {
    const initial = { preview: true, save_to_sent: false };
    const current = { preview: true, save_to_sent: false };
    expect(changes(SCHEMA, new Set(), initial, current)).toEqual({});
});

test("a checkbox that was ticked or unticked is sent either way", () => {
    const initial = { preview: true, save_to_sent: false };
    expect(changes(SCHEMA, new Set(), initial, { preview: false, save_to_sent: false })).toEqual({
        preview: false,
    });
    expect(changes(SCHEMA, new Set(), initial, { preview: true, save_to_sent: true })).toEqual({
        save_to_sent: true,
    });
});

test("a prefilled box that was emptied sends the empty value of its kind", () => {
    const initial = { name: "Work", port: 993, bcc: ["a@x"] };
    const current = { name: undefined, port: undefined, bcc: undefined };
    // A number has no empty value, so it is left out rather than sent as something it is not.
    expect(changes(SCHEMA, new Set(), initial, current)).toEqual({ name: "", bcc: [] });
});

test("a box that started empty and stayed empty sends nothing", () => {
    const initial = { name: undefined, port: undefined, bcc: undefined };
    expect(changes(SCHEMA, new Set(), initial, { ...initial })).toEqual({});
});

test("what was typed is sent as the tool expects it", () => {
    const initial = { name: undefined, port: undefined, bcc: undefined };
    const current = { name: "Private", port: 143, bcc: ["a@x", "b@x"] };
    expect(changes(SCHEMA, new Set(), initial, current)).toEqual(current);
});
