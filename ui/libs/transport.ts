// The one file that talks to Cockpit. Nothing else in the tree may name `cockpit`.
//
// Everything above this file sees a `Wire`: send a JSON-RPC message, get messages back. So replacing
// Cockpit means rewriting this file, plus a small server-side WebSocket relay, and no view changes. The
// daemon does all the real work, so there is no `cockpit.spawn` here, and configuration goes through the
// admin door's tools, so there is no `cockpit.file` either.

/** The slice of the `../base1/cockpit.js` global this file actually uses. */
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
 * Open one of a backend's doors. The default is `admin`, the door a page uses by convention. Pass an
 * empty string for a backend whose only door is the bare one, which is most of them.
 */
export async function openDoor(backend: string, door = "admin"): Promise<Wire> {
    const user = await cockpit.user();
    // A bare door has no suffix, so it is `mcp-<name>.sock`, matching `Door::stem` in the lib. Joining an
    // empty suffix with a dash would ask for `mcp-<name>-.sock`, which no daemon ever binds.
    const stem = door ? `mcp-${backend}-${door}` : `mcp-${backend}`;
    return open(`/run/user/${user.id}/${stem}.sock`);
}

export function open(path: string): Wire {
    const channel = cockpit.channel({ payload: "stream", unix: path });

    const handlers: ((msg: any) => void)[] = [];
    const closers: ((why: string) => void)[] = [];
    // A stream channel delivers arbitrary chunks, not whole lines. The newline is the frame, and a chunk
    // may split one, so hold the trailing fragment until a newline completes it.
    let tail = "";

    channel.addEventListener("message", (_event, payload) => {
        const chunk = String(payload);
        tail += chunk;
        // No newline means no complete frame, so there is nothing to split yet. Skipping the split keeps
        // a message that spans many chunks from re-scanning everything received so far on each one.
        if (!chunk.includes("\n")) return;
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
