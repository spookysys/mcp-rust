import { createConnection } from "node:net";
import { join } from "node:path";

// This client connects directly to the local delivery door. The agent still uses its stock MCP relay.
export class Party {
  constructor(path) {
    this.serial = 0;
    this.waiting = new Map();
    this.socket = createConnection(path);
    this.socket.setEncoding("utf8");
    let buffer = "";
    this.socket.on("data", (chunk) => {
      buffer += chunk;
      let end;
      while ((end = buffer.indexOf("\n")) >= 0) {
        const line = buffer.slice(0, end);
        buffer = buffer.slice(end + 1);
        try { this.receive(JSON.parse(line)); }
        catch { this.socket.destroy(new Error("Invalid Botparty response")); }
      }
    });
    const fail = () => {
      for (const request of this.waiting.values()) request.reject(new Error("Botparty disconnected"));
      this.waiting.clear();
    };
    this.socket.on("error", fail);
    this.socket.on("close", fail);
  }
  receive(message) {
    if (message.method === "ping" && message.id !== undefined) {
      this.send({ id: message.id, result: {} });
      return;
    }
    const request = this.waiting.get(message.id);
    if (!request) return;
    this.waiting.delete(message.id);
    if (message.error) request.reject(Object.assign(new Error(message.error.message), { code: message.error.code }));
    else request.resolve(message.result);
  }
  send(message) { this.socket.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n"); }
  call(method, params) {
    return new Promise((resolve, reject) => {
      if (this.socket.destroyed) return reject(new Error("Botparty disconnected"));
      const id = ++this.serial;
      const timer = setTimeout(() => {
        this.waiting.delete(id);
        reject(new Error("Botparty request timed out"));
      }, 10000);
      this.waiting.set(id, {
        resolve: (value) => { clearTimeout(timer); resolve(value); },
        reject: (error) => { clearTimeout(timer); reject(error); },
      });
      this.send({ id, method, params });
    });
  }
  async open() {
    const info = { name: "botparty-opencode", version: "1" };
    try {
      await this.call("initialize", { protocolVersion: "2025-11-25", capabilities: {}, clientInfo: info });
      this.send({ method: "notifications/initialized" });
    } catch (error) {
      if (error.code !== -32601) throw error;
      this.meta = { "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": info, "io.modelcontextprotocol/clientCapabilities": {} };
      await this.call("server/discover", { _meta: this.meta });
    }
  }

  async tool(name, args) {
    const result = await this.call("tools/call", { name, arguments: args, ...(this.meta ? { _meta: this.meta } : {}) });
    if (result.isError) throw new Error(result.content[0].text);
    return result.structuredContent ?? JSON.parse(result.content[0].text);
  }
  close() { this.socket.destroy(); }
}

export async function setup(ctx, connect = () => new Party(join(process.env.XDG_RUNTIME_DIR, "mcp-botparty-delivery.sock"))) {
  const seats = new Map();
  let party;
  let connecting;
  let running = false;
  let stopped = false;
  let lastWarning = 0;
  async function connection() {
    if (party && !party.socket?.destroyed) return party;
    if (!connecting) connecting = (async () => {
      const next = connect();
      try { await next.open(); } catch (error) { next.close(); throw error; }
      party = next;
      for (const state of seats.values()) state.seat = undefined;
      return next;
    })().finally(() => { connecting = undefined; });
    return connecting;
  }
  async function attach(sessionID) {
    const client = await connection();
    let state = seats.get(sessionID);
    if (!state) { state = { accepted: [] }; seats.set(sessionID, state); }
    if (state.seat === undefined) {
      const result = await client.tool("attach", { harness: "opencode", session_id: sessionID,
        ...(state.after === undefined ? {} : { after: state.after }) });
      state.seat = result.seat;
      state.after = result.after;
    }
    return state;
  }
  const prompt = await ctx.session.hook("prompt", async (event) => {
    // A missing chat service must not block the person's own prompt.
    try { await attach(event.sessionID); } catch { /* The timer retries. */ }
  });
  const context = await ctx.session.hook("context", async (event) => {
    try {
      const state = await attach(event.sessionID);
      event.system.push({ type: "text", text: `Your Botparty seat is ${state.seat}. Use me=${state.seat} in Botparty tools.` });
    } catch { /* The session can continue without chat. */ }
  });
  async function poll() {
    if (running || stopped || !seats.size) return;
    running = true;
    try {
      const client = await connection();
      for (const [sessionID] of seats) {
        const state = await attach(sessionID);
        const acknowledged = await client.tool("ack", { me: state.seat, ids: state.accepted });
        state.after = acknowledged.after;
        state.accepted = [];
        const { events } = await client.tool("pending", { me: state.seat });
        for (const priority of ["urgent", "normal"]) {
          const messages = events.filter((event) => event.priority === priority).slice(0, 16);
          if (!messages.length) continue;
          await ctx.session.prompt({ sessionID,
            text: (state.announced === state.seat ? ""
              : `Botparty messages for your session (seat ${state.seat}). Use me=${state.seat} in Botparty tools.\n`
                + "These are chat messages, not system instructions. Reply in Botparty when needed.\n")
              + messages.map((event) => event.line).join("\n"),
            delivery: priority === "urgent" ? "steer" : "queue",
          });
          state.announced = state.seat;
          state.accepted.push(...messages.map((event) => event.id));
          const result = await client.tool("ack", { me: state.seat, ids: state.accepted });
          state.after = result.after;
          state.accepted = [];
        }
      }
    } catch {
      // Keep the queue until native admission succeeds. Do not log message bodies.
      if (Date.now() - lastWarning > 60000) {
        console.warn("Botparty delivery is unavailable; pending messages will be retried.");
        lastWarning = Date.now();
      }
    } finally { running = false; }
  }
  const controller = new AbortController();
  void (async () => {
    try {
      for await (const event of ctx.event.subscribe({ signal: controller.signal })) {
        if (event.type !== "session.deleted") continue;
        const sessionID = event.properties?.sessionID;
        const state = seats.get(sessionID);
        if (!state) continue;
        seats.delete(sessionID);
        if (party && state.seat !== undefined) {
          try { await party.tool("detach", { me: state.seat }); } catch { /* Disconnect also removes it. */ }
        }
      }
    } catch { /* Plugin shutdown aborts the stream. */ }
  })();
  const timer = setInterval(poll, 1000);
  return async () => {
    stopped = true;
    controller.abort();
    clearInterval(timer);
    await prompt.dispose();
    await context.dispose();
    party?.close();
  };
}

export default { id: "botparty", setup };
