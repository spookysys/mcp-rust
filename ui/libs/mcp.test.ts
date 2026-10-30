import { expect, test } from "bun:test";
import { Mcp } from "./mcp.ts";
import type { Wire } from "./transport.ts";

test("connection closure rejects pending and future calls without another write", async () => {
    let close: (why: string) => void = () => {};
    const sent: unknown[] = [];
    const wire: Wire = {
        onMessage() {},
        onClose(handler) { close = handler; },
        send(message) { sent.push(message); },
        close() { close("closed"); },
    };
    const client = new Mcp(wire);
    const pending = client.call("human_say", { text: "preserve this draft" });
    close("terminated");
    await expect(pending).rejects.toThrow("connection terminated");
    await expect(client.call("human_say", { text: "retry" })).rejects.toThrow("Reload the page");
    await expect(client.resource("mcp://party")).rejects.toThrow("Reload the page");
    expect(sent).toHaveLength(1);
});
