// The one file that talks to Cockpit. Nothing else in the tree may name `cockpit`.
//
// Everything above this file sees a `Wire`: send a JSON-RPC message, get messages back. So replacing
// Cockpit means rewriting this file, plus a small server-side WebSocket relay, and no view changes. The
// daemon does all the real work, so there is no `cockpit.spawn` here, and configuration goes through the
// admin door's tools, so there is no `cockpit.file` either. The runtime directory is derived rather than
// read for the same reason: see `openDoor`.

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
 *
 * The daemon takes its runtime directory from `$XDG_RUNTIME_DIR`, and this file builds `/run/user/<uid>`.
 * Those are the same path, not a guess that usually works: systemd defines the per-user runtime directory
 * as `/run/user/<uid>`, logind sets `XDG_RUNTIME_DIR` from it, and a Cockpit session is a logind session.
 * Asking logind for it over D-Bus would return this same string, at the cost of a second Cockpit
 * subsystem in the one file that exists to keep Cockpit contact small.
 *
 * What that does not cover is a daemon started by hand with `XDG_RUNTIME_DIR` overridden, as the tests do.
 * No page can read another process's environment, so nothing here can find that daemon. `cargo xtask
 * status` reports the mismatch instead, because it runs in the session and holds both paths. If it
 * happens anyway, the failure names the path that was tried.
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
        // Name the socket in the reason. Cockpit says only "not-found", which sends the reader looking for
        // a broken page when the real answer is that the daemon is not installed, or not running, or that
        // its runtime directory is somewhere this file did not guess.
        const why = (options as { problem?: string })?.problem ?? "closed";
        for (const closer of closers) closer(`${why} (${path})`);
    });

    return {
        send: (msg) => channel.send(JSON.stringify(msg) + "\n"),
        onMessage: (handler) => handlers.push(handler),
        onClose: (handler) => closers.push(handler),
        close: () => channel.close(),
    };
}
