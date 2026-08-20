// A thin MCP client speaking the identical protocol the agents speak. The page has no private API of
// its own, so the two sides cannot drift out of sync.
//
// The daemon builds two ways: one serves MCP 2026-07-28, the other the older `initialize` era, and
// which one is installed is a choice made at build time. So this client probes and then speaks
// whichever it found, exactly as Claude Code does. That keeps the page working against either build,
// and it means the page is never the reason to prefer one.

import type { Wire } from "./transport.ts";

export interface Tool {
    name: string;
    /** A label for a person, when the daemon supplies one. `name` is still the identifier. */
    title?: string;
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

const MODERN = "2026-07-28";
const OLDER = "2025-11-25";
const SUBSCRIPTION_ID = "io.modelcontextprotocol/subscriptionId";

export class Mcp {
    private nextId = 1;
    private pending = new Map<number, { ok: (v: any) => void; fail: (e: Error) => void }>();
    private watching = new Map<string, () => void>();
    /** Which protocol the daemon on the other end serves. Settled once, by `probe`. */
    private modern = true;

    constructor(private wire: Wire) {
        wire.onMessage((msg) => this.receive(msg));
        wire.onClose((why) => {
            for (const { fail } of this.pending.values()) fail(new Error(`connection ${why}`));
            this.pending.clear();
        });
    }

    static async open(wire: Wire): Promise<Mcp> {
        const mcp = new Mcp(wire);
        await mcp.probe();
        return mcp;
    }

    /**
     * Find out which protocol the daemon serves.
     *
     * The newer one answers `server/discover`; the older one has never heard of it and refuses. Any
     * error therefore means the older build, and `initialize` is how that one opens. The era is a
     * property of the daemon, not of a request, so this runs once.
     */
    private async probe(): Promise<void> {
        try {
            await this.request("server/discover", {});
            return;
        } catch {
            this.modern = false;
        }
        await this.request("initialize", {
            protocolVersion: OLDER,
            capabilities: {},
            clientInfo: { name: "cockpit", version: "0" },
        });
        this.wire.send({ jsonrpc: "2.0", method: "notifications/initialized" });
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
        if (this.modern) await this.listen(uri);
        else await this.request("resources/subscribe", { uri });
        onChange();
    }

    /**
     * Open a subscription on the newer protocol.
     *
     * The request stays open: its reply is the stream of notifications that follows it, and a response
     * arrives only if the daemon ends the subscription itself. So this settles on the acknowledgment
     * the daemon must send first, which is why the pending entry is resolved from `receive` rather
     * than by a matching response.
     */
    private listen(uri: string): Promise<void> {
        return this.request("subscriptions/listen", {
            notifications: { resourceSubscriptions: [uri] },
        });
    }

    private request(method: string, params: Record<string, unknown>): Promise<any> {
        const id = this.nextId++;
        // Every request of the newer protocol declares what it is speaking, because no handshake
        // precedes it. The older one declared it once, in `initialize`.
        const body = this.modern
            ? {
                  ...params,
                  _meta: {
                      "io.modelcontextprotocol/protocolVersion": MODERN,
                      "io.modelcontextprotocol/clientInfo": { name: "cockpit", version: "0" },
                      "io.modelcontextprotocol/clientCapabilities": {},
                  },
              }
            : params;
        return new Promise((ok, fail) => {
            this.pending.set(id, { ok, fail });
            this.wire.send({ jsonrpc: "2.0", id, method, params: body });
        });
    }

    private receive(msg: any): void {
        if (msg.method === "notifications/resources/updated") {
            this.watching.get(msg.params?.uri)?.();
            return;
        }
        // The acknowledgment is what settles a `subscriptions/listen`, and it names the request that
        // opened it.
        if (msg.method === "notifications/subscriptions/acknowledged") {
            this.settle(msg.params?._meta?.[SUBSCRIPTION_ID], {});
            return;
        }
        if (msg.method !== undefined) return;

        // A response with nothing waiting for it is the daemon closing a subscription gracefully,
        // which needs no action here: the page is going away anyway.
        const waiting = this.pending.get(msg.id);
        if (!waiting) return;
        this.pending.delete(msg.id);
        if (msg.error) waiting.fail(new Error(msg.error.message ?? "failed"));
        else waiting.ok(msg.result);
    }

    private settle(id: unknown, result: unknown): void {
        if (typeof id !== "number") return;
        const waiting = this.pending.get(id);
        if (!waiting) return;
        this.pending.delete(id);
        waiting.ok(result);
    }
}
