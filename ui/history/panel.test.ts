// `bun test` runs this. It needs no DOM: the three decisions the History page makes - which rows to
// save, which boxes Autodetect may fill, and the line under a box - are pure functions of what the
// daemon reported and what the boxes hold.

import { expect, test } from "bun:test";

import { type Client, describe, holding, proposed, saving } from "./panel.ts";

/** A client as the status reports it, with the fields a test does not care about filled in. */
function client(over: Partial<Client> & { client: string }): Client {
    return {
        label: over.client,
        path: `/home/you/${over.client}`,
        autodetect: true,
        there: "a directory",
        sessions: 3,
        turns: 40,
        ...over,
    };
}

test("an untouched row is not saved", () => {
    const reported = [client({ client: "claude" })];
    const now = [{ client: "claude", path: "/home/you/claude", autodetect: true }];
    expect(saving(now, reported)).toEqual([]);
});

test("a path that changed, or a checkbox that moved, is saved", () => {
    const reported = [client({ client: "claude" }), client({ client: "codex" })];
    expect(
        saving(
            [
                { client: "claude", path: "/elsewhere", autodetect: true },
                { client: "codex", path: "/home/you/codex", autodetect: false },
            ],
            reported,
        ),
    ).toEqual([
        { client: "claude", path: "/elsewhere", autodetect: true },
        { client: "codex", path: "/home/you/codex", autodetect: false },
    ]);
});

// A client the daemon has never reported is one whose row has nothing to be compared against, and
// saving it would write a path nobody chose.
test("a row the daemon does not know about is left alone", () => {
    expect(saving([{ client: "agy", path: "/x", autodetect: true }], [])).toEqual([]);
});

test("autodetect fills the ticked boxes and only the ones that were found", () => {
    const findings = [
        { client: "claude", label: "Claude Code", found: true, path: "/found/claude", sessions: 2 },
        { client: "codex", label: "Codex", found: false, sessions: 0 },
        { client: "agy", label: "Agy", found: true, path: "/found/agy", sessions: 1 },
    ];
    expect(
        proposed(findings, [
            { client: "claude", checked: true },
            { client: "codex", checked: true },
            { client: "agy", checked: false },
        ]),
    ).toEqual([{ client: "claude", path: "/found/claude" }]);
});

test("a box nobody ticked is left as it is", () => {
    const findings = [{ client: "claude", label: "Claude Code", found: true, path: "/found", sessions: 2 }];
    expect(proposed(findings, [{ client: "claude", checked: false }])).toEqual([]);
});

test("a client with no path says so rather than showing nothing", () => {
    expect(describe(client({ client: "codex", path: "" }))).toBe(
        "No path, so this history is not read.",
    );
});

test("a client that was never found says that too", () => {
    expect(describe(client({ client: "agy", there: "", sessions: 0, turns: 0 }))).toBe(
        "not there: nothing in the index yet.",
    );
});

test("a client with a history says what is there and how much of it is indexed", () => {
    expect(
        describe(client({ client: "claude", sessions: 60, turns: 5910, newest: "2026-10-13T17:26+02:00" })),
    ).toBe("a directory: 60 conversations and 5910 turns in the index, newest 2026-10-13T17:26+02:00.");
});

test("a client's line names the conversations that left its store, and only those", () => {
    expect(holding({ sessions: 3, turns: 40 })).toBe("3, holding 40 turns");
    expect(holding({ sessions: 3, turns: 40, archived: 0, gone: 0 })).toBe("3, holding 40 turns");
    expect(holding({ sessions: 3, turns: 40, archived: 2, gone: 1 })).toBe(
        "3, holding 40 turns; 2 in the archive, 1 gone from the store",
    );
});
