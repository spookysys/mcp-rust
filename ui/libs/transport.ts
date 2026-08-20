// This file is the whole Cockpit boundary: no other file in the tree may mention it.
//
// Everything above it sees `Wire` — push a JSON-RPC message in, get messages out. That is why swapping
// Cockpit costs only this file plus a small server-side WebSocket relay and zero view changes. The
// daemon does all real work, so `cockpit.spawn` never appears; configuration goes through the admin
// door's tools, so `cockpit.file` never appears; and Cockpit i18n is unused.

/** The slice of the `../base1/cockpit.js` global this transport actually touches. */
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
 * Open one of a backend's doors.
 *
 * The daemon has no notion of an "admin" door — every door is just a socket serving what it was
 * declared with. That `admin` is the one you administer a backend through is a convention, and this
 * function is the only place in the UI that holds it.
 */
export async function openDoor(backend: string, door = "admin"): Promise<Wire> {
    const user = await cockpit.user();
    return open(`/run/user/${user.id}/mcp-${backend}-${door}.sock`);
}

export function open(path: string): Wire {
    const channel = cockpit.channel({ payload: "stream", unix: path });

    const handlers: ((msg: any) => void)[] = [];
    const closers: ((why: string) => void)[] = [];
    // A stream channel delivers arbitrary chunks, not lines: the newline is the frame and a chunk may
    // split one, so hold the trailing fragment until a newline completes it.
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
