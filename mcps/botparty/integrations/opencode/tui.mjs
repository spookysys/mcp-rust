import { setup as delivery } from "./index.mjs";

export function openSessions(ctx) {
  const ids = new Set();
  if (ctx.ui.tabs.enabled()) {
    for (const tab of ctx.ui.tabs.list()) {
      const id = typeof tab === "string" ? tab : tab.sessionID;
      if (id) ids.add(id);
    }
  }
  const route = ctx.ui.router.current();
  if (route.type === "session") ids.add(route.sessionID);
  return [...ids];
}

export function sessionReader(ctx, now = Date.now) {
  let nextCheck = 0;
  let lastSuccess;
  return async () => {
    const time = now();
    if (time >= nextCheck) {
      nextCheck = time + 10000;
      try {
        await ctx.client.server.info({ signal: AbortSignal.timeout(3000) });
        lastSuccess = time;
      } catch { /* Keep presence through a short reconnect, then remove stale sessions. */ }
    }
    return lastSuccess !== undefined && time - lastSuccess <= 90000 ? openSessions(ctx) : [];
  };
}

// Native user records survive short turns and client restarts. Botparty marks its own input.
export function userStarted(messages) {
  return messages.some(message => message.type === "user"
    && message.metadata?.botparty !== true
    && !message.text?.startsWith("Botparty messages for your session (seat ")
    && !message.text?.startsWith("[Botparty]")
    // Older deliveries did not carry metadata after the first message.
    && !/^\[\d+\] \d{4}-\d{2}-\d{2}T/.test(message.text ?? ""));
}

export async function setup(ctx, connect) {
  const present = sessionReader(ctx);
  const started = new Set();
  return delivery({
    async openSessions() {
      const open = await present();
      const eligible = [];
      for (const id of open) {
        if (!started.has(id)) {
          try {
            const messages = await ctx.client.session.context({ sessionID: id },
              { signal: AbortSignal.timeout(3000) });
            if (userStarted(messages)) started.add(id);
          } catch { /* An unknown session must not join. Retry after the native server recovers. */ }
        }
        if (started.has(id)) eligible.push(id);
      }
      return eligible;
    },
    name(sessionID) {
      return ctx.data?.session?.get(sessionID)?.title;
    },
    active: ctx.state?.session?.status ? (id) => {
      const status = ctx.state.session.status(id);
      return status !== undefined && status.type !== "idle";
    } : undefined,
    session: {
      async prompt(input) {
        const result = await ctx.client.session.prompt({
          ...input, location: ctx.location ?? ctx.data.location.default(),
        }, { signal: AbortSignal.timeout(10000) });
        if (result.error) throw new Error("OpenCode refused Botparty delivery");
      },
    },
  }, connect);
}

export default { id: "botparty.tui", setup };
