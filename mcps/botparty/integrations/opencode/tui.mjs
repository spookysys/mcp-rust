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

export async function setup(ctx, connect) {
  return delivery({
    openSessions: sessionReader(ctx),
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
