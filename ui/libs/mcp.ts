// A thin MCP client speaking the identical protocol the agents speak. The page has no private API of
// its own, so the two sides cannot drift out of sync.

import type { Wire } from "./transport.ts";

export interface Tool {
    name: string;
    description: string;
    inputSchema: Schema;
    _meta?: Record<string, unknown>;
}

export interface Schema {
    type?: string;
    properties?: Record<string, Schema>;
    required?: string[];
    description?: string;
    format?: string;
    enum?: string[];
}

const PROTOCOL = "2025-11-25";

export class Mcp {
    private nextId = 1;
    private pending = new Map<number, { ok: (v: any) => void; fail: (e: Error) => void }>();
    private watching = new Map<string, () => void>();

    constructor(private wire: Wire) {
        wire.onMessage((msg) => this.receive(msg));
        wire.onClose((why) => {
            for (const { fail } of this.pending.values()) fail(new Error(`connection ${why}`));
            this.pending.clear();
        });
    }

    static async open(wire: Wire): Promise<Mcp> {
        const mcp = new Mcp(wire);
        await mcp.request("initialize", {
            protocolVersion: PROTOCOL,
            capabilities: {},
            clientInfo: { name: "cockpit", version: "0" },
        });
        mcp.wire.send({ jsonrpc: "2.0", method: "notifications/initialized" });
        return mcp;
    }

    async tools(): Promise<Tool[]> {
        return (await this.request("tools/list", {})).tools ?? [];
    }

    /** A tool answer: the text, and whether the tool itself counted the call a failure. */
    async call(name: string, args: Record<string, unknown>): Promise<{ text: string; failed: boolean }> {
        const result = await this.request("tools/call", { name, arguments: args });
        return {
            text: result.content?.[0]?.text ?? "",
            failed: result.isError === true,
        };
    }

    /** Fetch a resource and parse it; by convention every resource here is JSON. */
    async resource(uri: string): Promise<any> {
        const result = await this.request("resources/read", { uri });
        return JSON.parse(result.contents?.[0]?.text ?? "null");
    }

    /**
     * Subscribe to a resource and fire the callback with its initial value. The daemon pushes on
     * change; nothing polls. The subscription is itself the daemon's sign that a page is looking, so
     * with none, it does no work for a page nobody has open.
     */
    async watch(uri: string, onChange: () => void): Promise<void> {
        this.watching.set(uri, onChange);
        await this.request("resources/subscribe", { uri });
        onChange();
    }

    private request(method: string, params: unknown): Promise<any> {
        const id = this.nextId++;
        return new Promise((ok, fail) => {
            this.pending.set(id, { ok, fail });
            this.wire.send({ jsonrpc: "2.0", id, method, params });
        });
    }

    private receive(msg: any): void {
        if (msg.method === "notifications/resources/updated") {
            this.watching.get(msg.params?.uri)?.();
            return;
        }
        const waiting = this.pending.get(msg.id);
        if (!waiting) return;
        this.pending.delete(msg.id);
        if (msg.error) waiting.fail(new Error(msg.error.message ?? "failed"));
        else waiting.ok(msg.result);
    }
}
