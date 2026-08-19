// The only file in this tree that knows Cockpit exists.
//
// Everything above it sees `Wire`: send a JSON-RPC message, get messages back. That is deliberate and
// load-bearing — replacing Cockpit with something of our own means rewriting this file and adding a
// small WebSocket relay on the server side, and no view changes at all. So: no `cockpit.spawn` (the
// daemon does everything, never the page), no `cockpit.file` (configuration goes through admin tools),
// and no Cockpit i18n.

/** What we use of the global that `../base1/cockpit.js` installs. */
declare const cockpit: {
    channel(options: Record<string, unknown>): {
        send(data: string): void;
        close(): void;
        addEventListener(
            name: "message" | "close" | "ready",
            cb: (event: unknown, payload?: unknown) => void,
        ): void;
    };
    user(): Promise<{ id: number; name: string; home: string }>;
};

export interface Wire {
    send(msg: unknown): void;
    onMessage(handler: (msg: any) => void): void;
    onClose(handler: (why: string) => void): void;
    close(): void;
}

/**
 * Open the admin socket of a backend.
 *
 * The admin door rather than the everyday one: a page wants the whole surface, and the admin door is a
 * superset, so one connection is enough.
 */
export async function openAdmin(backend: string): Promise<Wire> {
    const user = await cockpit.user();
    return open(`/run/user/${user.id}/mcp-${backend}-admin.sock`);
}

export function open(path: string): Wire {
    const channel = cockpit.channel({ payload: "stream", unix: path });

    const handlers: ((msg: any) => void)[] = [];
    const closers: ((why: string) => void)[] = [];
    // A stream channel delivers whatever arrived, which is not necessarily whole lines: the newline is
    // the frame, so hold the tail until one turns up.
    let tail = "";

    channel.addEventListener("message", (_event, payload) => {
        tail += String(payload);
        const lines = tail.split("\n");
        tail = lines.pop() ?? "";
        for (const line of lines) {
            if (!line.trim()) continue;
            let msg: unknown;
            try {
                msg = JSON.parse(line);
            } catch {
                console.warn("mcp: not JSON:", line);
                continue;
            }
            for (const handler of handlers) handler(msg);
        }
    });

    channel.addEventListener("close", (_event, options) => {
        const why = (options as { problem?: string })?.problem ?? "closed";
        for (const closer of closers) closer(why);
    });

    return {
        send: (msg) => channel.send(JSON.stringify(msg) + "\n"),
        onMessage: (handler) => handlers.push(handler),
        onClose: (handler) => closers.push(handler),
        close: () => channel.close(),
    };
}
