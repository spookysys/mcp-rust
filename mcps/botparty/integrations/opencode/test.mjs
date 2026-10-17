import { test } from "node:test";
import assert from "node:assert/strict";
import { setup } from "./index.mjs";

test("native admission uses queue and steer and retries an acknowledgement", async () => {
  const prompts = [];
  let pending = [
    { id: 1, priority: "normal", line: "normal test" },
    { id: 2, priority: "urgent", line: "urgent test" },
  ];
  let failAck = true;
  let seat = 7;
  const party = {
    socket: { destroyed: false },
    open: async () => { party.socket.destroyed = false; }, close: () => {},
    async tool(name, args) {
      if (name === "attach") return { seat, after: 0 };
      if (name === "pending") return { events: pending };
      if (name === "ack") {
        if (args.ids.length && failAck) { failAck = false; throw new Error("lost acknowledgement"); }
        pending = pending.filter((event) => !args.ids.includes(event.id));
        return { after: pending.length ? 0 : 2 };
      }
      throw new Error(name);
    },
  };
  const ctx = {
    openSessions: () => ["synthetic"],
    session: {
      async prompt(args) { prompts.push(args); },
    },
  };
  const cleanup = await setup(ctx, () => party);
  try {
    const end = Date.now() + 5000;
    while (pending.length && Date.now() < end) await new Promise((resolve) => setTimeout(resolve, 50));
    assert.equal(pending.length, 0);
    assert.deepEqual(prompts.map((prompt) => prompt.delivery), ["steer", "queue"]);
    assert.equal(prompts[0].sessionID, "synthetic");
    assert.match(prompts[0].text, /urgent test/);
    assert.doesNotMatch(prompts[0].text, /normal test/);
    assert.match(prompts[0].text, /Use me=7/);
    assert.equal(prompts[1].text, "[Botparty]\nnormal test");
    assert.deepEqual(prompts[1].metadata, { botparty: true });
    seat = 8;
    party.socket.destroyed = true;
    pending = [{ id: 3, priority: "normal", line: "new seat test" }];
    const reconnected = Date.now() + 5000;
    while (pending.length && Date.now() < reconnected) await new Promise((resolve) => setTimeout(resolve, 50));
    assert.equal(pending.length, 0);
    assert.match(prompts[2].text, /Use me=8/);
  } finally { await cleanup(); }
});

test("started terminal tabs rejoin while idle and leave when closed", async () => {
  const { setup: setupTerminal } = await import("./tui.mjs");
  let tabs = ["idle-session"];
  const attached = [];
  const detached = [];
  const party = {
    socket: { destroyed: false }, open: async () => {}, close() {},
    async tool(name, args) {
      if (name === "attach") { attached.push(args.session_id); return { seat: 11, after: 0 }; }
      if (name === "detach") { detached.push(args.me); return {}; }
      if (name === "ack") return { after: 0 };
      if (name === "pending") return { events: [] };
      throw new Error(name);
    },
  };
  const ctx = {
    ui: { tabs: { enabled: () => true, list: () => tabs }, router: { current: () => ({ type: "home" }) } },
    client: { server: { info: async () => ({}) }, session: { context: async () => [{ type: "user", text: "Synthetic task" }], prompt: async () => { throw new Error("No message expected"); } } },
  };
  const waitFor = async (condition) => {
    const end = Date.now() + 3000;
    while (!condition() && Date.now() < end) await new Promise(resolve => setTimeout(resolve, 20));
    assert.ok(condition());
  };
  let stop = await setupTerminal(ctx, () => party);
  try {
    await waitFor(() => attached.length === 1);
    await stop();
    stop = await setupTerminal(ctx, () => party);
    await waitFor(() => attached.length === 2);
    tabs = [];
    await waitFor(() => detached.length === 1);
    assert.deepEqual(attached, ["idle-session", "idle-session"]);
    assert.deepEqual(detached, [11]);
  } finally { await stop(); }
});

test("a session owned by another terminal does not block later tabs", async () => {
  const attached = [];
  const party = {
    socket: { destroyed: false }, open: async () => {}, close() {},
    async tool(name, args) {
      if (name === "attach") {
        if (args.session_id === "shared") throw new Error("another connection owns this session");
        attached.push(args.session_id);
        return { seat: 12, after: 0 };
      }
      if (name === "ack") return { after: 0 };
      if (name === "pending") return { events: [] };
      throw new Error(name);
    },
  };
  const cleanup = await setup({
    openSessions: () => ["shared", "another"],
    session: { async hook() { return { dispose() {} }; } },
  }, () => party);
  try {
    const end = Date.now() + 3000;
    while (!attached.length && Date.now() < end) await new Promise(resolve => setTimeout(resolve, 20));
    assert.deepEqual(attached, ["another"]);
  } finally { await cleanup(); }
});

test("the server hook supplies identity without creating presence", async () => {
  const { default: plugin } = await import("./index.mjs");
  let callback;
  let disposed = false;
  const cleanup = await plugin.setup({ session: {
    async hook(name, handler) {
      assert.equal(name, "context");
      callback = handler;
      return { dispose() { disposed = true; } };
    },
  } });
  const event = { sessionID: "synthetic-session", system: [] };
  await callback(event);
  assert.match(event.system[0].text, /session_id is synthetic-session/);
  await cleanup();
  assert.ok(disposed);
});

test("idle native renames refresh the same seat and failed reads preserve the name", async () => {
  const { setup: setupTerminal } = await import("./tui.mjs");
  let title = "First native name";
  let offline = false;
  const names = [];
  const party = {
    socket: { destroyed: false }, open: async () => {}, close() {},
    async tool(name, args) {
      if (name === "attach") { names.push(args.name); return { seat: 11, after: 0 }; }
      if (name === "pending") { assert.equal(args.me, 11); return { events: [] }; }
      throw new Error(name);
    },
  };
  const ctx = {
    ui: { tabs: { enabled: () => false }, router: { current: () => ({ type: "session", sessionID: "idle" }) } },
    data: { session: { get(sessionID) {
      assert.equal(sessionID, "idle");
      return offline ? undefined : { title };
    } } },
    client: { server: { info: async () => ({}) }, session: {
      async context() { return [{ type: "user", text: "Synthetic task" }]; },
      async prompt() { throw new Error("Rename must not start a model turn"); },
    } },
  };
  const waitForName = async (value) => {
    const count = names.length;
    const end = Date.now() + 3000;
    while (names.length === count && Date.now() < end) await new Promise(resolve => setTimeout(resolve, 20));
    assert.ok(names.length > count);
    assert.equal(names.at(-1), value);
  };
  const stop = await setupTerminal(ctx, () => party);
  try {
    await waitForName(title);
    title = "Renamed " + "x".repeat(100);
    await waitForName(title);
    offline = true;
    await waitForName(undefined);
    offline = false;
    title = "";
    await waitForName("");
  } finally { await stop(); }
});

test("an unresponsive native server expires idle presence and recovery restores it", async () => {
  const { sessionReader } = await import("./tui.mjs");
  let time = 0;
  let responding = true;
  const read = sessionReader({
    ui: { tabs: { enabled: () => false }, router: { current: () => ({ type: "session", sessionID: "idle" }) } },
    client: { server: { async info() { if (!responding) throw new Error("unresponsive"); } } },
  }, () => time);
  assert.deepEqual(await read(), ["idle"]);
  responding = false;
  time = 10000;
  assert.deepEqual(await read(), ["idle"]);
  time = 100000;
  assert.deepEqual(await read(), []);
  responding = true;
  time = 110000;
  assert.deepEqual(await read(), ["idle"]);
});


test("only a user task admits a session, including after a short completed turn", async () => {
  const { userStarted } = await import("./tui.mjs");
  assert.equal(userStarted([]), false);
  assert.equal(userStarted([{ type: "synthetic", text: "context" }]), false);
  assert.equal(userStarted([{ type: "user", text: "message", metadata: { botparty: true } }]), false);
  assert.equal(userStarted([{ type: "user", text: "[Botparty]\nmessage" }]), false);
  assert.equal(userStarted([{ type: "user", text: "Botparty messages for your session (seat 7)." }]), false);
  assert.equal(userStarted([{ type: "user", text: "A completed task" }, { type: "assistant" }]), true);
});


test("an empty tab waits for a user record and does not re-read history after admission", async () => {
  const { setup: setupTerminal } = await import("./tui.mjs");
  let messages = [{ type: "user", text: "delivery", metadata: { botparty: true } }];
  let reads = 0;
  let attached = 0;
  const party = {
    socket: { destroyed: false }, async open() {}, close() {},
    async tool(name) {
      if (name === "attach") { attached++; return { seat: 9, after: 0 }; }
      if (name === "pending") return { events: [] };
      throw new Error(name);
    },
  };
  const stop = await setupTerminal({
    ui: { tabs: { enabled: () => false }, router: { current: () => ({ type: "session", sessionID: "blank" }) } },
    client: { server: { async info() {} }, session: {
      async context() { reads++; return messages; },
      async prompt() { throw new Error("No delivery expected"); },
    } },
  }, () => party);
  try {
    await new Promise(resolve => setTimeout(resolve, 1200));
    assert.equal(attached, 0);
    messages.push({ type: "user", text: "Task completed between polls" });
    await new Promise(resolve => setTimeout(resolve, 1200));
    assert.equal(attached, 1);
    const admittedReads = reads;
    await new Promise(resolve => setTimeout(resolve, 1200));
    assert.equal(reads, admittedReads);
    assert.equal(attached, 2);
  } finally { await stop(); }
});
