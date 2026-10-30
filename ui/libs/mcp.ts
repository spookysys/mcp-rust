// A small MCP client for the page, speaking the same protocol as the agents. The page has no private
// API of its own, so it cannot drift from what the daemon serves.
//
// The daemon is built for one of two protocols, decided at build time. So this client probes once, then
// speaks whichever it found - the same thing Claude Code does - which keeps the page working against
// either build.

import type { Wire } from "./transport.ts";

export interface Tool {
    name: string;
    /** A label for a person. The tool is still called by `name`. */
    title?: string;
    description: string;
    inputSchema: Schema;
    /** The behaviour hints. A client is told to treat them as untrusted; here they only shape a button. */
    annotations?: { readOnlyHint?: boolean; destructiveHint?: boolean };
    /** `group` is the heading the backend put this tool under for the page. */
    _meta?: { group?: string };
}

export interface Schema {
    type?: string;
    properties?: Record<string, Schema>;
    required?: string[];
    description?: string;
    format?: string;
    enum?: string[];
    /** JSON Schema's way to pair a value with a person-facing name: `{const, title}` per choice. */
    oneOf?: { const: string; title?: string }[];
    /** Where this field goes in a form, lowest first. A schema arrives in name order, which is
     * rarely the order a person reads in. Clients that do not know the key ignore it. */
    order?: number;
    items?: Schema;
    default?: unknown;
}

const MODERN = "2026-07-28";
const OLDER = "2025-11-25";
const SUBSCRIPTION_ID = "io.modelcontextprotocol/subscriptionId";

/**
 * How long a request may wait before the page gives up.
 *
 * A round trip costs microseconds, so this is only reached when the daemon has stopped answering
 * altogether - a tool holding a lock, or a writer thread that is blocked. Without it the promise never
 * settles, and the page sits empty with nothing to tell a fault from a slow load. A tool that can take
 * longer than this should report progress and return, rather than hold the call open.
 */
const TIMEOUT = 30_000;

/**
 * An error the daemon itself sent, as opposed to a connection that failed.
 *
 * `probe` needs the difference: a daemon that refuses a method is alive and older, while a wire that
 * broke must not be asked a second question.
 */
class Fault extends Error {
    constructor(
        readonly code: number,
        message: string,
    ) {
        super(message);
    }
}

export class Mcp {
    private nextId = 1;
    private pending = new Map<number, { ok: (v: any) => void; fail: (e: Error) => void }>();
    private watching = new Map<string, (() => void)[]>();
    /** Which protocol the daemon serves. Set once, by `probe`. */
    private modern = true;
    /** The handshake's result as it came: server info, capabilities, instructions. */
    handshake: any = {};
    /** Why the connection closed, once it has. A request after that fails at once. */
    private closed?: string;

    constructor(private wire: Wire) {
        wire.onMessage((msg) => this.receive(msg));
        wire.onClose((why) => {
            this.closed = why;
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
     * The newer one answers `server/discover`. The older one has never heard of it and refuses, so any
     * error means the older build, and `initialize` is how that one opens. This runs once, because the
     * protocol is a property of the daemon, not of a request.
     */
    private async probe(): Promise<void> {
        try {
            this.handshake = await this.request("server/discover", {});
            return;
        } catch (e) {
            // Only the daemon answering means the older build. A closed or timed-out connection has to
            // propagate: asking `initialize` on a wire that has already failed waits for a reply that
            // cannot arrive, and the page would stay blank with no error to show.
            if (!(e instanceof Fault)) throw e;
            this.modern = false;
        }
        this.handshake = await this.request("initialize", {
            protocolVersion: OLDER,
            capabilities: {},
            clientInfo: { name: "cockpit", version: "0" },
        });
        this.wire.send({ jsonrpc: "2.0", method: "notifications/initialized" });
    }

    /** Every tool on the door. */
    tools(): Promise<Tool[]> {
        return this.list("tools/list", "tools");
    }

    /**
     * Everything of one kind on the door: `tools/list` under `tools`, `resources/list` under
     * `resources`, `resources/templates/list` under `resourceTemplates`, `prompts/list` under
     * `prompts`. The daemon pages its lists, three items to a page, so this follows `nextCursor` until
     * the daemon stops sending one. Reading only the first page looks correct on a door with three
     * tools and silently drops the rest on every other door.
     */
    async list(method: string, key: string): Promise<any[]> {
        const items: any[] = [];
        let cursor: string | undefined;
        do {
            const result = await this.request(method, cursor ? { cursor } : {});
            items.push(...(result[key] ?? []));
            cursor = result.nextCursor;
        } while (cursor);
        return items;
    }

    /** Hang up. A listing that is done has no reason to stay counted as a connection. */
    close(): void {
        this.wire.close();
    }

    /** Call a tool, and return its text and whether the tool itself counted the call a failure. */
    async call(name: string, args: Record<string, unknown>): Promise<{ text: string; failed: boolean }> {
        const result = await this.request("tools/call", { name, arguments: args });
        return {
            text: result.content?.[0]?.text ?? "",
            failed: result.isError === true,
        };
    }

    /** Read a resource and parse it as JSON, which by convention every resource here is. */
    async resource(uri: string): Promise<any> {
        const result = await this.request("resources/read", { uri });
        return JSON.parse(result.contents?.[0]?.text ?? "null");
    }

    /**
     * Subscribe to a resource, and call `onChange` now and on every later update.
     *
     * The daemon pushes on change; nothing polls. The subscription is itself how the daemon knows a page
     * is watching, so with no page open it does no work.
     */
    async watch(uri: string, onChange: () => void): Promise<void> {
        // One subscription per resource, however many parts of the page watch it.
        const watchers = this.watching.get(uri);
        if (watchers) {
            watchers.push(onChange);
        } else {
            this.watching.set(uri, [onChange]);
            if (this.modern) await this.listen(uri);
            else await this.request("resources/subscribe", { uri });
        }
        onChange();
    }

    // Open a subscription on the newer protocol. The request stays open: its reply is the stream of
    // updates, so it is settled by the acknowledgment the daemon sends first (see `receive`), not by a
    // matching response.
    private listen(uri: string): Promise<void> {
        return this.request("subscriptions/listen", {
            notifications: { resourceSubscriptions: [uri] },
        });
    }

    private request(method: string, params: Record<string, unknown>): Promise<any> {
        // A daemon that restarts takes its sockets with it, and the page keeps its dead wire. Without
        // this, every later call waits out the timeout instead of saying what happened.
        if (this.closed) {
            return Promise.reject(
                new Error(`the connection to the daemon ${this.closed}. Reload the page.`),
            );
        }
        const id = this.nextId++;
        // The newer protocol has no handshake, so every request declares what it speaks. The older one
        // declared it once, in `initialize`.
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
            const timer = setTimeout(() => {
                this.pending.delete(id);
                fail(new Error(`${method} went unanswered for ${TIMEOUT} ms`));
            }, TIMEOUT);
            this.pending.set(id, {
                ok: (v) => {
                    clearTimeout(timer);
                    ok(v);
                },
                fail: (e) => {
                    clearTimeout(timer);
                    fail(e);
                },
            });
            this.wire.send({ jsonrpc: "2.0", id, method, params: body });
        });
    }

    private receive(msg: any): void {
        if (msg.method === "notifications/resources/updated") {
            for (const onChange of this.watching.get(msg.params?.uri) ?? []) onChange();
            return;
        }
        // The acknowledgment settles a `subscriptions/listen`, and it names the request that opened it,
        // so it resolves through the same path as an ordinary reply.
        const ack = msg.method === "notifications/subscriptions/acknowledged";
        if (!ack && msg.method !== undefined) return;
        const id = ack ? msg.params?._meta?.[SUBSCRIPTION_ID] : msg.id;

        // A response with nothing waiting for it is the daemon closing a subscription. The page is going
        // away anyway, so there is nothing to do.
        const waiting = this.pending.get(id);
        if (!waiting) return;
        this.pending.delete(id);
        if (msg.error) waiting.fail(new Fault(msg.error.code, msg.error.message ?? "failed"));
        else waiting.ok(ack ? {} : msg.result);
    }
}
