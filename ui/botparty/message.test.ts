import { expect, test } from "bun:test";
import { message } from "./message.ts";

test("a leading exclamation mark requests urgent delivery", () => {
    expect(message("! Please check this")).toEqual({ text: "Please check this", priority: "urgent" });
    expect(message("  !Check this\nSecond line  ")).toEqual({ text: "Check this\nSecond line", priority: "urgent" });
});

test("punctuation elsewhere does not change normal delivery", () => {
    expect(message("Thanks!")).toEqual({ text: "Thanks!", priority: "normal" });
    expect(message("Ready")).toEqual({ text: "Ready", priority: "normal" });
});

test("a priority prefix alone is not a message", () => {
    expect(message("!  ").text).toBe("");
});
