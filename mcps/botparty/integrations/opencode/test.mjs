import { test } from "node:test";
import assert from "node:assert/strict";
import { setup } from "./index.mjs";

test("native admission uses queue and steer and retries an acknowledgement", async () => {
  const hooks = {};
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
    session: {
      async hook(name, callback) { hooks[name] = callback; return { dispose: async () => {} }; },
      async prompt(args) { prompts.push(args); },
    },
    event: { async *subscribe() {} },
  };
  const cleanup = await setup(ctx, () => party);
  try {
    await hooks.prompt({ sessionID: "synthetic" });
    const event = { sessionID: "synthetic", system: [] };
    await hooks.context(event);
    assert.match(event.system[0].text, /me=7/);
    const end = Date.now() + 5000;
    while (pending.length && Date.now() < end) await new Promise((resolve) => setTimeout(resolve, 50));
    assert.equal(pending.length, 0);
    assert.deepEqual(prompts.map((prompt) => prompt.delivery), ["steer", "queue"]);
    assert.equal(prompts[0].sessionID, "synthetic");
    assert.match(prompts[0].text, /urgent test/);
    assert.doesNotMatch(prompts[0].text, /normal test/);
    assert.match(prompts[0].text, /Use me=7/);
    assert.equal(prompts[1].text, "normal test");
    seat = 8;
    party.socket.destroyed = true;
    pending = [{ id: 3, priority: "normal", line: "new seat test" }];
    const reconnected = Date.now() + 5000;
    while (pending.length && Date.now() < reconnected) await new Promise((resolve) => setTimeout(resolve, 50));
    assert.equal(pending.length, 0);
    assert.match(prompts[2].text, /Use me=8/);
  } finally { await cleanup(); }
});
