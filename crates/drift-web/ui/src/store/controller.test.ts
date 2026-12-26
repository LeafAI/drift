import { describe, expect, test } from "bun:test";
import type { SocketHandlers } from "../acp/socket";
import type { AuthApi, LoginResult, Probe } from "../auth/api";
import { CLOSE_SESSION_ENDED, Controller, HISTORY_PAGE, type Clock } from "./controller";

/** A manually driven clock: nothing happens until `advance` says so. */
class FakeClock implements Clock {
  t = 1_000;
  private timers = new Map<number, { at: number; fn: () => void }>();
  private next = 1;
  now() { return this.t; }
  setTimeout(fn: () => void, ms: number) { const id = this.next++; this.timers.set(id, { at: this.t + ms, fn }); return id; }
  clearTimeout(h: unknown) { this.timers.delete(h as number); }
  advance(ms: number) {
    const end = this.t + ms;
    for (;;) {
      const due = [...this.timers.entries()].filter(([, v]) => v.at <= end).sort((a, b) => a[1].at - b[1].at)[0];
      if (!due) break;
      this.timers.delete(due[0]);
      this.t = due[1].at;
      due[1].fn();
    }
    this.t = end;
  }
  get pending() { return this.timers.size; }
}

/** A server the test plays by hand. */
class FakeServer {
  sockets: Array<{ url: string; handlers: SocketHandlers; sent: any[]; closed: boolean }> = [];
  open = (url: string, handlers: SocketHandlers) => {
    const s = { url, handlers, sent: [] as any[], closed: false };
    this.sockets.push(s);
    return { send: (t: string) => s.sent.push(JSON.parse(t)), close: () => { s.closed = true; } };
  };
  get last() { return this.sockets[this.sockets.length - 1]!; }
  /** Opens the newest socket and answers initialize + session/list. */
  /** Whether `initialize` says the server can page history. Off by default: an older server. */
  pagesHistory = false;
  /** Whether it can also send just what came after a message. */
  resumes = false;
  async connect(sessions: unknown[] = [], idx = this.sockets.length - 1, queuePromotion = false) {
    const s = this.sockets[idx]!;
    s.handlers.onOpen();
    await tick();
    const meta = {
      ...(queuePromotion && { "cc.leafai/sessionQueue": { promote: "_cc.leafai/session/promote", dequeue: "_cc.leafai/session/dequeue", progress: "_cc.leafai/session/queueProgress" } }),
      ...(this.pagesHistory && { "cc.leafai/sessionHistory": { version: 1, limit: "cc.leafai/historyLimit", since: "cc.leafai/historySince", page: "_cc.leafai/session/history", maxLimit: 1000, ...(this.resumes && { inline: "cc.leafai/historyInline", after: "cc.leafai/historyAfter", checkpoints: "cc.leafai/historyCheckpoints" }) } }),
    };
    this.answer(s, "initialize", { protocolVersion: 1, ...(Object.keys(meta).length > 0 ? { agentCapabilities: { _meta: meta } } : {}) });
    await tick();
    this.answer(s, "session/list", { sessions });
    await tick();
  }
  answer(s: { handlers: SocketHandlers; sent: any[] }, method: string, result: unknown) {
    const req = [...s.sent].reverse().find((m) => m.method === method && m.id !== undefined);
    if (!req) throw new Error(`no pending ${method}; saw ${s.sent.map((m) => m.method)}`);
    s.handlers.onMessage(JSON.stringify({ jsonrpc: "2.0", id: req.id, result }));
  }
  push(s: { handlers: SocketHandlers }, method: string, params: unknown) {
    s.handlers.onMessage(JSON.stringify({ jsonrpc: "2.0", method, params }));
  }
  request(s: { handlers: SocketHandlers }, id: number, method: string, params: unknown) {
    s.handlers.onMessage(JSON.stringify({ jsonrpc: "2.0", id, method, params }));
  }
}
const tick = () => new Promise((r) => setTimeout(r, 0));

/** A scripted login API: `probe` answers in order (then repeats the last), `login` answers from a queue. */
function fakeAuth(probes: Probe[] = ["disabled"], logins: LoginResult[] = []) {
  const calls = { probe: 0, login: [] as Array<[string, string]>, logout: 0 };
  const api: AuthApi = {
    probe: async () => probes[Math.min(calls.probe++, probes.length - 1)]!,
    login: async (u, p) => { calls.login.push([u, p]); return logins.shift() ?? { kind: "invalid" }; },
    logout: async () => { calls.logout++; },
  };
  return { api, calls };
}

function rig(token: string | null = null, auth?: AuthApi) {
  const server = new FakeServer();
  const clock = new FakeClock();
  const c = new Controller({ location: { protocol: "http:", host: "h:1", hash: "" }, token, openSocket: server.open, clock, cwd: "/work", ...(auth && { auth }) });
  return { c, server, clock, state: () => c.store.get() };
}
const chunk = (sid: string, text: string) => ({ sessionId: sid, update: { sessionUpdate: "agent_message_chunk", content: { type: "text", text } } });
const SESSION = { sessionId: "s1", cwd: "/p", title: "First", updatedAt: "2026-10-08T00:00:00Z" };

describe("connecting", () => {
  test("browser sessions cannot start without an explicit project directory", async () => {
    const server = new FakeServer();
    const c = new Controller({ location: { protocol: "http:", host: "h:1", hash: "" }, token: null, openSocket: server.open, clock: new FakeClock() });
    c.start();
    await server.connect([]);
    expect(await c.newSession()).toBeNull();
    expect(await c.newSession(undefined, "   ")).toBeNull();
    expect(server.last.sent.filter((m) => m.method === "session/new")).toHaveLength(0);
    expect(c.store.get().error).toContain("Select a project folder");
    const pending = c.newSession(undefined, "/project/with spaces");
    await tick();
    expect(server.last.sent.find((m) => m.method === "session/new")?.params.cwd).toBe("/project/with spaces");
    server.answer(server.last, "session/new", { sessionId: "n2" });
    await tick();
    server.answer(server.last, "session/list", { sessions: [{ sessionId: "n2", cwd: "/project/with spaces", title: "ACP Session" }] });
    expect(await pending).toBe("n2");
  });

  test("opens the socket at /acp on the page's host, carrying the token if there is one", () => {
    const a = rig(); a.c.start();
    expect(a.server.last.url).toBe("ws://h:1/acp");
    const b = rig("tok en"); b.c.start();
    expect(b.server.last.url).toBe("ws://h:1/acp?token=tok%20en");
  });

  test("initialises, then lists sessions, then reports connected", async () => {
    const { c, server, state } = rig(); c.start();
    expect(state().status.kind).toBe("connecting");
    await server.connect([SESSION]);
    expect(state().status.kind).toBe("connected");
    expect(state().app.sessions.map((s) => s.id)).toEqual(["s1"]);
    expect(server.last.sent.map((m) => m.method)).toEqual(["initialize", "session/list", "_cc.leafai/provider/list"]);
  });
});

describe("reconnecting", () => {
  test("a dropped connection reconnects with growing delays, and resets once it works again", async () => {
    const { c, server, clock, state } = rig(); c.start();
    await server.connect();
    server.last.handlers.onClose(1006, "");
    expect(state().status).toEqual({ kind: "reconnecting", attempt: 1 });
    expect(server.sockets).toHaveLength(1);
    clock.advance(499); expect(server.sockets).toHaveLength(1);
    clock.advance(1); expect(server.sockets).toHaveLength(2);
    server.last.handlers.onClose(1006, ""); // the retry is refused too (never opened)
    clock.advance(1000); expect(server.sockets).toHaveLength(3);
    await server.connect([], 2);
    expect(state().status.kind).toBe("connected");
    server.last.handlers.onClose(1006, "");
    clock.advance(500); // back to the first delay, not the grown one
    expect(server.sockets).toHaveLength(4);
  });

  test("the delay is capped", async () => {
    const { c, server, clock } = rig(); c.start();
    await server.connect();
    for (let i = 0; i < 12; i++) { server.last.handlers.onClose(1006, ""); clock.advance(15_000); }
    expect(server.sockets.length).toBe(13);
    server.last.handlers.onClose(1006, "");
    clock.advance(14_999); expect(server.sockets).toHaveLength(13);
    clock.advance(1); expect(server.sockets).toHaveLength(14);
  });

  test("a login session ending is not retried in a loop: it shows the sign-in form", async () => {
    const { c, server, clock, state } = rig(null, fakeAuth(["enabled"]).api); c.start();
    await server.connect();
    server.last.handlers.onClose(CLOSE_SESSION_ENDED, "session ended");
    expect(state().status).toEqual({ kind: "login_required", reason: "session_ended" });
    clock.advance(60_000);
    expect(server.sockets).toHaveLength(1);
  });

  test("being refused with no login on the server is a token problem, not retried forever", async () => {
    const { c, server, clock, state } = rig(null, fakeAuth(["disabled"]).api); c.start();
    server.last.handlers.onClose(1006, "");
    await tick();
    expect(state().status.kind).toBe("unauthorized");
    clock.advance(60_000);
    expect(server.sockets).toHaveLength(1);
  });

  test("being refused by a server that has login shows the sign-in form", async () => {
    const { c, server, clock, state } = rig(null, fakeAuth(["enabled"]).api); c.start();
    server.last.handlers.onClose(1006, "");
    await tick();
    expect(state().status).toEqual({ kind: "login_required", reason: "refused" });
    expect(state().loginEnabled).toBe(true);
    clock.advance(60_000);
    expect(server.sockets).toHaveLength(1);
  });

  test("a reconnect refused by a server with login means the session ended, even if the close frame was lost", async () => {
    const { c, server, clock, state } = rig(null, fakeAuth(["enabled"]).api); c.start();
    await server.connect();
    server.last.handlers.onClose(1006, "");        // dropped with no close frame
    clock.advance(500);
    server.last.handlers.onClose(1006, "");        // the retry is refused: cookie gone
    await tick();
    expect(state().status).toEqual({ kind: "login_required", reason: "session_ended" });
  });

  test("a refusal because the server is unreachable keeps retrying rather than asking for a login", async () => {
    const { c, server, clock, state } = rig(null, fakeAuth(["unreachable"]).api); c.start();
    server.last.handlers.onClose(1006, "");
    await tick();
    expect(state().status.kind).toBe("reconnecting");
    clock.advance(500);
    expect(server.sockets).toHaveLength(2);
  });

  test("a refusal because the page's origin is not allowed says so and does not retry", async () => {
    const { c, server, clock, state } = rig(null, fakeAuth(["forbidden"]).api); c.start();
    server.last.handlers.onClose(1006, "");
    await tick();
    expect(state().status.kind).toBe("failed");
    clock.advance(60_000);
    expect(server.sockets).toHaveLength(1);
  });

  test("with no way to sign in at all, a refusal is treated as a token problem", async () => {
    const { c, server, state } = rig(); c.start();
    server.last.handlers.onClose(1006, "");
    await tick();
    expect(state().status.kind).toBe("unauthorized");
  });

  test("a probe that finishes after a newer attempt began is ignored", async () => {
    let release!: (p: Probe) => void;
    const slow: AuthApi = {
      probe: () => new Promise<Probe>((r) => { release = r; }),
      login: async () => ({ kind: "invalid" }), logout: async () => {},
    };
    const { c, server, state } = rig(null, slow); c.start();
    server.last.handlers.onClose(1006, "");
    c.retryNow(); // a newer attempt starts while the probe is still out
    release("enabled");
    await tick();
    expect(state().status.kind).toBe("connecting");
  });

  test("a repeated refusal after the server had worked is retried, not blamed on a token", async () => {
    const { c, server, clock, state } = rig(null, fakeAuth(["disabled"]).api); c.start();
    await server.connect();
    server.last.handlers.onClose(1006, "");        // drops once opened -> reconnect path
    clock.advance(500);
    server.last.handlers.onClose(1006, "");        // refused on the retry (never opened)
    await tick();
    expect(state().status.kind).toBe("reconnecting");
  });

  test("retryNow (after signing in) reconnects at once and forgets the failures", () => {
    const { c, server, state } = rig(); c.start();
    server.last.handlers.onClose(1006, "");
    c.retryNow();
    expect(server.sockets).toHaveLength(2);
    expect(state().status.kind).toBe("connecting");
  });

  test("a reconnect reloads the session that was open, and keeps nothing from the dead socket", async () => {
    const { c, server, clock, state } = rig(); c.start();
    await server.connect([SESSION]);
    void c.load("s1"); await tick();
    server.answer(server.last, "session/load", { modes: { currentModeId: "ask", availableModes: [] } });
    await tick();
    server.last.handlers.onClose(1006, "");
    clock.advance(500);
    await server.connect([SESSION], 1);
    const sent = server.sockets[1]!.sent.map((m) => m.method);
    expect(sent).toContain("session/load");
    expect(state().app.activeId).toBe("s1");
  });

  test("messages from a socket that has been replaced are ignored", async () => {
    const { c, server, clock, state } = rig(); c.start();
    await server.connect([SESSION]);
    void c.load("s1"); await tick();
    server.answer(server.last, "session/load", {});
    const old = server.sockets[0]!;
    old.handlers.onClose(1006, "");
    clock.advance(500);
    server.push(old, "session/update", chunk("s1", "STALE"));
    expect(JSON.stringify(state().app)).not.toContain("STALE");
  });
});

describe("loading a session", () => {
  test("history is replayed after the load response, and 'replaying' ends after a quiet period", async () => {
    const { c, server, clock, state } = rig(); c.start();
    await server.connect([SESSION]);
    const loading = c.load("s1"); await tick();
    expect(state().app.open["s1"]!.replaying).toBe(true);
    server.answer(server.last, "session/load", { modes: null });
    await loading;
    // The response is not the end: history keeps arriving after it.
    server.push(server.last, "session/update", { sessionId: "s1", update: { sessionUpdate: "user_message_chunk", content: { type: "text", text: "q" } } });
    clock.advance(200);
    server.push(server.last, "session/update", chunk("s1", "a"));
    expect(state().app.open["s1"]!.replaying).toBe(true);
    clock.advance(249);
    expect(state().app.open["s1"]!.replaying).toBe(true);
    clock.advance(1);
    expect(state().app.open["s1"]!.replaying).toBe(false);
    expect(state().app.open["s1"]!.items.map((i) => i.kind)).toEqual(["user", "assistant"]);
  });

  test("loading the same session again does not duplicate its messages", async () => {
    const { c, server, clock, state } = rig(); c.start();
    await server.connect([SESSION]);
    for (let i = 0; i < 3; i++) {
      const p = c.load("s1"); await tick();
      server.answer(server.last, "session/load", {});
      await p;
      server.push(server.last, "session/update", chunk("s1", "history"));
      clock.advance(300);
    }
    expect(state().app.open["s1"]!.items).toHaveLength(1);
  });

  test("an empty session still finishes replaying", async () => {
    const { c, server, clock, state } = rig(); c.start();
    await server.connect([SESSION]);
    const p = c.load("s1"); await tick();
    server.answer(server.last, "session/load", {});
    await p;
    clock.advance(250);
    expect(state().app.open["s1"]!.replaying).toBe(false);
  });

  test("a failed load is shown, not thrown", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    const p = c.load("nope"); await tick();
    const req = server.last.sent.find((m) => m.method === "session/load")!;
    server.last.handlers.onMessage(JSON.stringify({ id: req.id, error: { code: -32602, message: "session not found: nope" } }));
    await p;
    expect(state().error).toContain("session not found");
  });
});

describe("paging history", () => {
  const HISTORY = "_cc.leafai/session/history";
  const C1 = { index: 40, ts: "2026-01-01T00:00:40Z", digest: "d40" };
  const C2 = { index: 8, ts: "2026-01-01T00:00:08Z", digest: "d8" };
  const userChunk = (text: string) => ({ sessionUpdate: "user_message_chunk", content: { type: "text", text } });
  const agentChunk = (text: string) => ({ sessionUpdate: "agent_message_chunk", content: { type: "text", text } });
  const texts = (state: () => any, id = "s1") => state().app.open[id].items.map((i: any) => i.text);
  const requests = (server: FakeServer, method: string) => server.last.sent.filter((m) => m.method === method);

  /** A connected controller with `s1` loaded: its newest message showing, more before it. */
  async function loaded(position: unknown = { hasMore: true, cursor: C1 }) {
    const r = rig(); r.server.pagesHistory = true; r.c.start();
    await r.server.connect([SESSION]);
    const loading = r.c.load("s1"); await tick();
    r.server.answer(r.server.last, "session/load", { modes: null, _meta: { history: position } });
    await loading;
    r.server.push(r.server.last, "session/update", chunk("s1", "newest"));
    r.clock.advance(300);
    return r;
  }

  test("a server that pages is asked for one page; an older one is asked as before", async () => {
    const paging = await loaded();
    expect(requests(paging.server, "session/load")[0].params._meta).toEqual({ "cc.leafai/historyLimit": HISTORY_PAGE });
    expect(paging.state().app.open["s1"]!.history).toMatchObject({ hasMore: true, cursor: C1, loading: false });

    const old = rig(); old.c.start();
    await old.server.connect([SESSION]);
    const loading = old.c.load("s1"); await tick();
    expect(requests(old.server, "session/load")[0].params._meta).toBeUndefined();
    old.server.answer(old.server.last, "session/load", { modes: null });
    await loading;
    // The whole history arrived, so there is nothing to page and nothing is asked.
    expect(old.state().app.open["s1"]!.history).toBeUndefined();
    expect(await old.c.loadOlder("s1")).toBe(false);
    expect(requests(old.server, HISTORY)).toHaveLength(0);
  });

  test("a server that pages but sent everything leaves nothing to page", async () => {
    const { c, server, state } = await loaded({ hasMore: false, cursor: C1 });
    expect(state().app.open["s1"]!.history).toMatchObject({ hasMore: false });
    expect(await c.loadOlder("s1")).toBe(false);
    expect(requests(server, HISTORY)).toHaveLength(0);
  });

  test("an older page is asked for by cursor and put in front of what is showing", async () => {
    const { c, server, state } = await loaded();
    const older = c.loadOlder("s1"); await tick();
    expect(state().app.open["s1"]!.history!.loading).toBe(true);
    expect(requests(server, HISTORY)[0].params).toEqual({ sessionId: "s1", before: C1, limit: HISTORY_PAGE });
    server.answer(server.last, HISTORY, { sessionId: "s1", hasMore: true, cursor: C2, updates: [userChunk("old question"), agentChunk("old answer, ")] });
    expect(await older).toBe(true);
    expect(texts(state)).toEqual(["old question", "old answer, newest"]);
    expect(state().app.open["s1"]!.history).toMatchObject({ hasMore: true, cursor: C2, loading: false });

    // The next page is asked for from where this one started, and ends the paging.
    const oldest = c.loadOlder("s1"); await tick();
    expect(requests(server, HISTORY)[1].params.before).toEqual(C2);
    server.answer(server.last, HISTORY, { sessionId: "s1", hasMore: false, cursor: null, updates: [userChunk("first"), agentChunk("first answer")] });
    expect(await oldest).toBe(false);
    expect(texts(state)).toEqual(["first", "first answer", "old question", "old answer, newest"]);
    expect(await c.loadOlder("s1")).toBe(false);
    expect(requests(server, HISTORY)).toHaveLength(2);
  });

  test("only one request for older history is in flight at a time", async () => {
    const { c, server } = await loaded();
    const first = c.loadOlder("s1");
    expect(await c.loadOlder("s1")).toBe(false);
    await tick();
    expect(requests(server, HISTORY)).toHaveLength(1);
    server.answer(server.last, HISTORY, { hasMore: false, cursor: null, updates: [] });
    await first;
  });

  test("live output arriving while a page is fetched stays after it", async () => {
    const { c, server, state } = await loaded();
    const older = c.loadOlder("s1"); await tick();
    server.push(server.last, "session/update", { sessionId: "s1", update: userChunk("live") });
    server.answer(server.last, HISTORY, { hasMore: false, cursor: null, updates: [userChunk("old")] });
    await older;
    expect(texts(state)).toEqual(["old", "newest", "live"]);
  });

  test("a failed request is shown as failed and can be retried", async () => {
    const { c, server, state } = await loaded();
    const failing = c.loadOlder("s1"); await tick();
    const req = requests(server, HISTORY)[0];
    server.last.handlers.onMessage(JSON.stringify({ jsonrpc: "2.0", id: req.id, error: { code: -32603, message: "boom" } }));
    expect(await failing).toBe(false);
    expect(state().app.open["s1"]!.history).toMatchObject({ failed: true, loading: false, hasMore: true });
    expect(state().error).toBeNull(); // a note in the transcript, not a page-level error

    const retry = c.loadOlder("s1"); await tick();
    expect(state().app.open["s1"]!.history!.failed).toBeUndefined();
    server.answer(server.last, HISTORY, { hasMore: false, cursor: null, updates: [userChunk("old")] });
    await retry;
    expect(texts(state)).toEqual(["old", "newest"]);
  });

  test("a cursor the server no longer knows ends the paging with an explanation", async () => {
    const { c, server, state } = await loaded();
    const older = c.loadOlder("s1"); await tick();
    const req = requests(server, HISTORY)[0];
    server.last.handlers.onMessage(JSON.stringify({ jsonrpc: "2.0", id: req.id, error: { code: -32602, message: "history cursor not found", data: { reason: "cursor_not_found" } } }));
    expect(await older).toBe(false);
    expect(state().app.open["s1"]!.history).toMatchObject({ hasMore: false, cursor: null });
    expect(state().notices.map((n) => n.text).join(" ")).toContain("compacted");
    expect(await c.loadOlder("s1")).toBe(false);
    expect(requests(server, HISTORY)).toHaveLength(1);
  });

  test("a page that answers after the session was loaded again is dropped", async () => {
    const { c, server, state, clock } = await loaded();
    const stale = c.loadOlder("s1"); await tick();
    const reload = c.load("s1"); await tick();
    server.answer(server.last, "session/load", { modes: null, _meta: { history: { hasMore: true, cursor: C1 } } });
    await reload;
    server.push(server.last, "session/update", chunk("s1", "fresh"));
    clock.advance(300);
    server.answer(server.last, HISTORY, { hasMore: false, cursor: null, updates: [userChunk("STALE")] });
    expect(await stale).toBe(false);
    expect(texts(state)).toEqual(["fresh"]);
    expect(state().app.open["s1"]!.history).toMatchObject({ hasMore: true, cursor: C1, loading: false });
  });

  test("nothing is asked while the session is still replaying", async () => {
    const r = rig(); r.server.pagesHistory = true; r.c.start();
    await r.server.connect([SESSION]);
    const loading = r.c.load("s1"); await tick();
    expect(await r.c.loadOlder("s1")).toBe(false);
    r.server.answer(r.server.last, "session/load", { modes: null, _meta: { history: { hasMore: true, cursor: C1 } } });
    await loading;
    expect(await r.c.loadOlder("s1")).toBe(false); // replay not finished
    expect(requests(r.server, HISTORY)).toHaveLength(0);
  });

  test("loading again asks for everything back to the oldest message that was showing", async () => {
    const { c, server, clock } = await loaded();
    const older = c.loadOlder("s1"); await tick();
    server.answer(server.last, HISTORY, { hasMore: true, cursor: C2, updates: [userChunk("scrolled back to")] });
    await older;

    // The connection drops and comes back: the open tab is loaded again.
    server.last.handlers.onClose(1006, "");
    clock.advance(500);
    await server.connect([SESSION], 1);
    const again = requests(server, "session/load")[0];
    expect(again.params._meta).toMatchObject({ "cc.leafai/historyLimit": HISTORY_PAGE, "cc.leafai/historySince": C2 });
  });

  test("a dropped connection does not leave a page marked as loading", async () => {
    const { c, server, state, clock } = await loaded();
    void c.loadOlder("s1"); await tick();
    expect(state().app.open["s1"]!.history!.loading).toBe(true);
    server.last.handlers.onClose(1006, "");
    expect(state().app.open["s1"]!.history!.loading).toBe(false);
    clock.advance(500);
  });

  test("loading everything pages until the beginning, in large pages", async () => {
    const { c, server, state } = await loaded();
    const all = c.loadAllHistory("s1"); await tick();
    expect(requests(server, HISTORY)[0].params.limit).toBeGreaterThan(HISTORY_PAGE);
    server.answer(server.last, HISTORY, { hasMore: true, cursor: C2, updates: [userChunk("b")] });
    await tick();
    expect(requests(server, HISTORY)).toHaveLength(2);
    server.answer(server.last, HISTORY, { hasMore: false, cursor: null, updates: [agentChunk("a")] });
    await all;
    expect(texts(state)).toEqual(["a", "b", "newest"]);
    expect(state().app.open["s1"]!.history).toMatchObject({ hasMore: false });
  });

  test("a malformed page is a failure, not a silent end of history", async () => {
    const { c, server, state } = await loaded();
    const older = c.loadOlder("s1"); await tick();
    server.answer(server.last, HISTORY, { updates: "nope" });
    expect(await older).toBe(false);
    expect(state().app.open["s1"]!.history).toMatchObject({ failed: true, hasMore: true });
  });
});

describe("going on after a lost connection", () => {
  const at = (index: number) => ({ index, ts: "2026-01-01T00:00:00Z", digest: `d${index}` });
  const say = (role: "user" | "agent", text: string) => ({ sessionUpdate: `${role}_message_chunk`, content: { type: "text", text } });
  const loads = (server: FakeServer) => server.last.sent.filter((m) => m.method === "session/load");
  const texts = (state: () => any) => state().app.open["s1"].items.map((i: any) => i.text);
  const answer = (server: FakeServer, history: object) => server.answer(server.last, "session/load", { modes: null, _meta: { history: { hasMore: true, cursor: at(28), ...history } } });
  const checkpoint = (server: FakeServer, turn: string, index: number) => server.push(server.last, "_cc.leafai/session/checkpoint", { sessionId: "s1", turn, cursor: at(index) });

  async function opened() {
    const r = rig(); r.server.pagesHistory = r.server.resumes = true; r.c.start();
    await r.server.connect([SESSION]);
    const loading = r.c.load("s1"); await tick();
    answer(r.server, { resumed: false, updates: [say("user", "q1"), say("agent", "a1")], end: at(59) });
    await loading;
    return r;
  }
  async function reconnect(r: Awaited<ReturnType<typeof opened>>) {
    r.server.last.handlers.onClose(1006, "");
    r.clock.advance(500);
    await r.server.connect([SESSION], 1);
  }

  test("opening asks for the newest page only, in the response", async () => {
    const { server, state } = await opened();
    expect(server.last.sent[0].params._meta["cc.leafai/historyCheckpoints"]).toBe(true);
    expect(loads(server)[0].params._meta).toEqual({ "cc.leafai/historyLimit": HISTORY_PAGE, "cc.leafai/historyInline": true });
    expect(texts(state)).toEqual(["q1", "a1"]);
    expect(state().app.open["s1"]).toMatchObject({ replaying: false, history: { hasMore: true, cursor: at(28) } });
  });

  test("reconnecting asks only for what came after the last message, and never blanks the page", async () => {
    const r = await opened();
    const shown = r.state().app.open["s1"]!.items;
    await reconnect(r);
    expect(loads(r.server)[0].params._meta).toMatchObject({ "cc.leafai/historyAfter": at(59) });
    expect(r.state().app.open["s1"]).toMatchObject({ replaying: false });
    expect(r.state().app.open["s1"]!.items).toEqual(shown);
    answer(r.server, { resumed: true, cursor: at(60), updates: [say("user", "q2"), say("agent", "a2")], end: at(61) });
    await tick();
    expect(texts(r.state)).toEqual(["q1", "a1", "q2", "a2"]);
    shown.forEach((item, i) => expect(r.state().app.open["s1"]!.items[i]).toBe(item));
    // Where the loaded part begins has not moved: paging back goes on from there.
    expect(r.state().app.open["s1"]!.history).toMatchObject({ hasMore: true, cursor: at(28) });
  });

  test("a turn cut off halfway goes on from its prompt", async () => {
    const r = await opened();
    void r.c.send("s1", "q2"); await tick();
    checkpoint(r.server, "started", 60);
    r.server.push(r.server.last, "session/update", chunk("s1", "half"));
    await reconnect(r);
    expect(loads(r.server)[0].params._meta["cc.leafai/historyAfter"]).toEqual(at(60));
    answer(r.server, { resumed: true, updates: [say("agent", "half and the rest")], end: at(61) });
    await tick();
    expect(texts(r.state)).toEqual(["q1", "a1", "q2", "half and the rest"]);
  });

  test("a message that is gone falls back to the newest page", async () => {
    const r = await opened();
    await reconnect(r);
    answer(r.server, { resumed: false, cursor: at(2), updates: [say("agent", "summary")], end: at(9) });
    await tick();
    expect(texts(r.state)).toEqual(["summary"]);
    expect(r.state().app.open["s1"]!.history).toMatchObject({ cursor: at(2) });
  });

  test("a turn seen only in part is completed when it ends", async () => {
    const r = await opened();
    r.server.push(r.server.last, "session/update", chunk("s1", " tail of someone else's turn"));
    checkpoint(r.server, "ended", 61);
    await tick();
    expect(loads(r.server)).toHaveLength(2);
    expect(loads(r.server)[1].params._meta["cc.leafai/historyAfter"]).toEqual(at(59));
  });

  test("a turn followed from start to end needs no loading", async () => {
    const r = await opened();
    void r.c.send("s1", "q2"); await tick();
    checkpoint(r.server, "started", 60);
    r.server.push(r.server.last, "session/update", chunk("s1", "a2"));
    checkpoint(r.server, "ended", 61);
    await tick();
    expect(loads(r.server)).toHaveLength(1);
  });
});

describe("prompting", () => {
  async function ready(queuePromotion = false) {
    const r = rig(); r.c.start();
    await r.server.connect([SESSION], undefined, queuePromotion);
    const p = r.c.load("s1"); await tick();
    r.server.answer(r.server.last, "session/load", {});
    await p;
    return r;
  }

  test("the user's message appears at once, the session is busy until the turn ends", async () => {
    const { c, server, state } = await ready();
    const sending = c.send("s1", "  hello  "); await tick();
    expect(state().app.open["s1"]!.busy).toBe(true);
    expect(state().app.open["s1"]!.items.at(-1)).toMatchObject({ kind: "user", text: "hello" });
    server.push(server.last, "session/update", chunk("s1", "hi!"));
    server.answer(server.last, "session/prompt", { stopReason: "end_turn" });
    await sending;
    expect(state().app.open["s1"]!.busy).toBe(false);
    expect(state().app.open["s1"]!.items.map((i) => i.kind)).toEqual(["user", "assistant"]);
  });

  test("a lost socket reattaches to the turn without sending it twice and Stop still works", async () => {
    const { c, server, state, clock } = await ready(true);
    const sending = c.send("s1", "continue once");
    await tick();
    const prompt = server.last.sent.find(m => m.method === "session/prompt");
    expect(prompt.params._meta["cc.leafai/keepRunning"]).toBe(true);
    expect(prompt.params._meta["cc.leafai/queueRequest"]).toBeDefined();
    server.last.handlers.onClose(1006, "");
    await sending;
    clock.advance(500);
    await server.connect([{ ...SESSION, _meta: { active: true, running: true } }]);
    const load = server.last.sent.find(m => m.method === "session/load");
    expect(load.params._meta["cc.leafai/replayBeforeResponse"]).toBe(true);
    server.answer(server.last, "session/load", {});
    await tick();
    expect(state().app.open.s1).toMatchObject({ busy: true, replaying: false });
    expect(server.last.sent.some(m => m.method === "session/prompt")).toBe(false);
    c.stop("s1");
    expect(server.last.sent.at(-1)).toMatchObject({ method: "session/cancel", params: { sessionId: "s1" } });
    c.dispose();
  });

  test("the session remains busy until all queued prompt responses settle", async () => {
    const { c, server, state } = await ready();
    const a = c.send("s1", "first");
    const b = c.send("s1", "second");
    await tick();
    const reqs = server.last.sent.filter(m => m.method === "session/prompt");
    expect(reqs.length).toBe(2);
    server.last.handlers.onMessage(JSON.stringify({id:reqs[0]!.id,result:{stopReason:"cancelled"}}));
    await a;
    expect(state().app.open["s1"]!.busy).toBe(true);
    server.last.handlers.onMessage(JSON.stringify({id:reqs[1]!.id,result:{stopReason:"end_turn"}}));
    await b;
    expect(state().app.open["s1"]!.busy).toBe(false);
  });

  test("queue progress tracks the exact request, promotion does not resend, and transcript follows execution order", async () => {
    const { c, server, state } = await ready(true);
    const a = c.send("s1", "active");
    const b = c.send("s1", "first pending");
    const d = c.send("s1", "second pending");
    await tick();
    const reqs = server.last.sent.filter(m => m.method === "session/prompt");
    expect(reqs.length).toBe(3);
    const progress = (i: number, status: "queued" | "started") => server.push(server.last, "_cc.leafai/session/queueProgress", {
      sessionId:"s1", client_id:reqs[i]!.params._meta["cc.leafai/queueRequest"], request_id:status === "queued" ? "p"+i : null, status,
    });
    progress(0,"queued"); progress(0,"started"); progress(1,"queued"); progress(2,"queued");
    expect(state().app.open.s1!.queued?.map(p=>p.text)).toEqual(["first pending","second pending"]);
    expect(state().app.open.s1!.items.map(i=>i.kind === "user" ? i.text : i.kind)).toEqual(["active"]);
    const promoting=c.promotePrompt("s1","p2"); await tick();
    expect(server.last.sent.at(-1)).toMatchObject({method:"_cc.leafai/session/promote",params:{sessionId:"s1",request_id:"p2"}});
    expect(state().app.open.s1!.queued?.[1]?.promoting).toBe(true);
    server.answer(server.last,"_cc.leafai/session/promote",{promoted:true,request_id:"p2"}); await promoting;
    expect(state().app.open.s1!.queued?.map(p=>p.requestId)).toEqual(["p2","p1"]);
    expect(server.last.sent.filter(m=>m.method==="session/prompt").length).toBe(3);
    const finish=(i:number,stopReason:string)=>server.last.handlers.onMessage(JSON.stringify({id:reqs[i]!.id,result:{stopReason}}));
    finish(0,"cancelled"); progress(2,"started"); server.push(server.last,"session/update",chunk("s1","urgent reply"));
    finish(2,"end_turn"); progress(1,"started"); server.push(server.last,"session/update",chunk("s1","ordinary reply")); finish(1,"end_turn");
    await Promise.all([a,b,d]);
    expect(state().app.open.s1!.queued).toEqual([]);
    expect(state().app.open.s1!.items.map(i=>i.kind === "user" ? i.text : i.kind)).toEqual(["active","second pending","assistant","first pending","assistant"]);
    expect(state().app.open.s1!.busy).toBe(false);
    const count=server.last.sent.length;
    await c.promotePrompt("s1","p2");
    expect(server.last.sent.length).toBe(count);
  });

  test("removing a queued message dequeues it cleanly without running it or showing a stale notice", async () => {
    const { c, server, state } = await ready(true);
    const a = c.send("s1", "active");
    const b = c.send("s1", "drop me");
    const d = c.send("s1", "keep me");
    await tick();
    const reqs = server.last.sent.filter(m => m.method === "session/prompt");
    const progress = (i: number, status: "queued" | "started") => server.push(server.last, "_cc.leafai/session/queueProgress", {
      sessionId: "s1", client_id: reqs[i]!.params._meta["cc.leafai/queueRequest"], request_id: status === "queued" ? "p" + i : null, status,
    });
    progress(0, "queued"); progress(0, "started"); progress(1, "queued"); progress(2, "queued");
    expect(state().app.open.s1!.queued?.map(p => p.text)).toEqual(["drop me", "keep me"]);

    const removing = c.removeQueuedPrompt("s1", "p1");
    await tick();
    expect(server.last.sent.at(-1)).toMatchObject({ method: "_cc.leafai/session/dequeue", params: { sessionId: "s1", request_id: "p1" } });
    expect(state().app.open.s1!.queued?.[0]?.removing).toBe(true);
    server.answer(server.last, "_cc.leafai/session/dequeue", { removed: true, request_id: "p1" });
    await removing;
    expect(state().app.open.s1!.queued?.map(p => p.text)).toEqual(["keep me"]);

    const finish = (i: number, stopReason: string) => server.last.handlers.onMessage(JSON.stringify({ id: reqs[i]!.id, result: { stopReason } }));
    finish(1, "cancelled");
    await b;
    expect(state().notices.some(n => n.text.includes("removed before execution"))).toBe(false);

    // A stale remove (message already started) notifies without clearing other state.
    const stale = c.removeQueuedPrompt("s1", "p2");
    await tick();
    server.answer(server.last, "_cc.leafai/session/dequeue", { removed: false, request_id: "p2" });
    await stale;
    expect(state().notices.some(n => n.text.includes("no longer queued"))).toBe(true);

    finish(0, "end_turn");
    progress(2, "started");
    finish(2, "end_turn");
    await Promise.all([a, d]);
    expect(state().app.open.s1!.queued).toEqual([]);
    expect(state().app.open.s1!.items.map(i => i.kind === "user" ? i.text : i.kind)).toEqual(["active", "keep me"]);
    expect(state().app.open.s1!.busy).toBe(false);
  });

  test("an empty or blank message sends nothing", async () => {
    const { c, server } = await ready();
    const before = server.last.sent.length;
    await c.send("s1", "   \n ");
    expect(server.last.sent.length).toBe(before);
  });

  test("a failed prompt clears busy and shows the error", async () => {
    const { c, server, state } = await ready();
    const p = c.send("s1", "x"); await tick();
    const req = server.last.sent.find((m) => m.method === "session/prompt")!;
    server.last.handlers.onMessage(JSON.stringify({ id: req.id, error: { code: -32603, message: "provider failed" } }));
    await p;
    expect(state().app.open["s1"]!.busy).toBe(false);
    expect(state().error).toContain("provider failed");
  });

  test("stop sends a cancel for that session", async () => {
    const { c, server } = await ready();
    c.stop("s1");
    expect(server.last.sent.at(-1)).toEqual({ jsonrpc: "2.0", method: "session/cancel", params: { sessionId: "s1" } });
  });

  test("actions while disconnected are shown as an error and do not throw", async () => {
    const { c, server, state } = await ready();
    server.last.handlers.onClose(1006, "");
    await expect(c.send("s1", "x")).resolves.toBeUndefined();
    expect(state().error).toBe("not connected");
  });
});

describe("new sessions and modes", () => {
  test("a new session opens, becomes active, and carries its modes", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([]);
    const p = c.newSession(); await tick();
    const req = server.last.sent.find((m) => m.method === "session/new")!;
    expect(req.params).toMatchObject({ cwd: "/work" });
    server.answer(server.last, "session/new", { sessionId: "n1", modes: { currentModeId: "ask", availableModes: [{ id: "ask", name: "Ask" }] } });
    await tick();
    server.answer(server.last, "session/list", { sessions: [{ sessionId: "n1", cwd: "/work", title: "ACP Session" }] });
    expect(await p).toBe("n1");
    expect(state().app.activeId).toBe("n1");
    expect(state().app.open["n1"]!.modes?.current).toBe("ask");
  });

  test("changing the mode updates it once the server accepts", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    const l = c.load("s1"); await tick();
    server.answer(server.last, "session/load", { modes: { currentModeId: "ask", availableModes: [{ id: "ask", name: "Ask" }, { id: "plan", name: "Plan" }] } });
    await l;
    const p = c.setMode("s1", "plan"); await tick();
    expect(state().app.open["s1"]!.modes?.current).toBe("ask");
    server.answer(server.last, "session/set_mode", {});
    await p;
    expect(state().app.open["s1"]!.modes?.current).toBe("plan");
  });
});

describe("approvals", () => {
  const params = (id: string, approvalId: string | undefined = "appr-1") => ({
    sessionId: "s1", toolCall: { toolCallId: "c1", title: "shell_exec requires permission", kind: "execute" },
    options: [{ optionId: "allow-once", name: "Allow once", kind: "allow_once" }, { optionId: "reject-once", name: "Reject once", kind: "reject_once" }],
    ...(approvalId ? { _meta: { approvalId } } : {}),
  });

  test("a request shows up, is answered under its own id, and clears", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    server.request(server.last, 41, "session/request_permission", params("41"));
    await tick();
    expect(state().approvals).toHaveLength(1);
    c.answerApproval(state().approvals[0]!.request, { outcome: "selected", optionId: "allow-once" });
    await tick();
    expect(server.last.sent.at(-1)).toEqual({ jsonrpc: "2.0", id: 41, result: { outcome: { outcome: "selected", optionId: "allow-once" } } });
    expect(state().approvals).toHaveLength(0);
  });

  test("another device answering first closes the dialog and releases our reply", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    server.request(server.last, 41, "session/request_permission", params("41"));
    await tick();
    server.push(server.last, "session/update", { sessionId: "s1", update: { sessionUpdate: "session_info_update" },
      _meta: { permissionResolved: { approvalId: "appr-1", outcome: "answered", optionId: "allow-once" } } });
    await tick();
    expect(state().approvals).toHaveLength(0);
    expect(server.last.sent.at(-1)).toMatchObject({ id: 41, result: { outcome: { outcome: "cancelled" } } });
    expect(state().app.approvalsSettled["appr-1"]).toMatchObject({ outcome: "answered", optionId: "allow-once" });
  });

  test("a late answer to an already-settled approval is ignored, not sent twice", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    server.request(server.last, 41, "session/request_permission", params("41"));
    await tick();
    const req = state().approvals[0]!.request;
    server.push(server.last, "session/update", { sessionId: "s1", update: { sessionUpdate: "session_info_update" },
      _meta: { permissionResolved: { approvalId: "appr-1", outcome: "answered" } } });
    await tick();
    const sentBefore = server.last.sent.length;
    c.answerApproval(req, { outcome: "selected", optionId: "allow-once" });
    await tick();
    expect(server.last.sent.length).toBe(sentBefore);
  });

  test("the same approval re-sent (a reconnect) keeps one dialog", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    server.request(server.last, 41, "session/request_permission", params("41"));
    server.request(server.last, 42, "session/request_permission", params("42"));
    await tick();
    expect(state().approvals).toHaveLength(1);
    c.answerApproval(state().approvals[0]!.request, { outcome: "selected", optionId: "reject-once" });
    await tick();
    expect(server.last.sent.some((m) => m.id === 42 && m.result?.outcome?.optionId === "reject-once")).toBe(true);
  });

  test("a dropped connection closes open dialogs: nothing can be answered over a dead socket", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    server.request(server.last, 41, "session/request_permission", params("41"));
    await tick();
    server.last.handlers.onClose(1006, "");
    expect(state().approvals).toHaveLength(0);
  });

  test("two different approvals are both kept, oldest first", async () => {
    const { c, server, state, clock } = rig(); c.start();
    await server.connect([SESSION]);
    server.request(server.last, 1, "session/request_permission", params("1", "appr-1"));
    clock.advance(5);
    server.request(server.last, 2, "session/request_permission", params("2", "appr-2"));
    await tick();
    expect(state().approvals.map((a) => a.request.approvalId)).toEqual(["appr-1", "appr-2"]);
  });
});

describe("disposal", () => {
  test("a disposed controller stops reconnecting and ignores late messages", async () => {
    const { c, server, clock } = rig(); c.start();
    await server.connect();
    server.last.handlers.onClose(1006, "");
    c.dispose();
    clock.advance(60_000);
    expect(server.sockets).toHaveLength(1);
  });
});

describe("notices about approvals decided elsewhere", () => {
  const params = (approvalId = "appr-1") => ({
    sessionId: "s1", toolCall: { toolCallId: "c1", title: "shell_exec requires permission", kind: "execute", _meta: { toolName: "shell_exec" } },
    options: [
      { optionId: "allow-once", name: "Allow once", kind: "allow_once" },
      { optionId: "reject-once", name: "Reject once", kind: "reject_once" },
    ],
    _meta: { approvalId },
  });
  const resolved = (approvalId: string, outcome: string, optionId?: string) => ({
    sessionId: "s1", update: { sessionUpdate: "session_info_update" },
    _meta: { permissionResolved: { approvalId, outcome, ...(optionId ? { optionId } : {}) } },
  });

  test("a prompt closed by another device's answer says so, naming the answer", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    server.request(server.last, 7, "session/request_permission", params());
    await tick();
    server.push(server.last, "session/update", resolved("appr-1", "answered", "allow-once"));
    await tick();
    expect(state().approvals).toHaveLength(0);
    expect(state().notices.map((n) => n.text)).toEqual(["Answered on another device: Allow once"]);
  });

  test("a cancelled turn closes the prompt and says it was cancelled", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    server.request(server.last, 7, "session/request_permission", params());
    await tick();
    server.push(server.last, "session/update", resolved("appr-1", "cancelled"));
    await tick();
    expect(state().notices[0]!.text).toContain("cancelled");
  });

  test("a timeout is reported as a denial, not left unexplained", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    server.request(server.last, 7, "session/request_permission", params());
    await tick();
    server.push(server.last, "session/update", resolved("appr-1", "expired"));
    await tick();
    expect(state().notices[0]!.text).toContain("denied");
  });

  test("when our own answer lost the race to a different one, we are told it was not used", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    server.request(server.last, 7, "session/request_permission", params());
    await tick();
    c.answerApproval(state().approvals[0]!.request, { outcome: "selected", optionId: "allow-once" });
    await tick();
    // The other device answered at the same moment and its answer won.
    server.push(server.last, "session/update", resolved("appr-1", "answered", "reject-once"));
    await tick();
    const text = state().notices.map((n) => n.text).join("|");
    expect(text).toContain("Allow once");
    expect(text).toContain("not used");
    expect(text).toContain("Reject once");
    expect(state().notices[0]!.tone).toBe("warn");
  });

  test("when our answer is the one that counted there is nothing to report", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    server.request(server.last, 7, "session/request_permission", params());
    await tick();
    c.answerApproval(state().approvals[0]!.request, { outcome: "selected", optionId: "allow-once" });
    await tick();
    server.push(server.last, "session/update", resolved("appr-1", "answered", "allow-once"));
    await tick();
    expect(state().notices).toEqual([]);
  });

  test("a notice goes away by itself and can be dismissed", async () => {
    const { c, server, state, clock } = rig(); c.start();
    await server.connect([SESSION]);
    server.request(server.last, 7, "session/request_permission", params("a"));
    server.request(server.last, 8, "session/request_permission", params("b"));
    await tick();
    server.push(server.last, "session/update", resolved("a", "cancelled"));
    server.push(server.last, "session/update", resolved("b", "cancelled"));
    await tick();
    expect(state().notices).toHaveLength(2);
    c.dismissNotice(state().notices[0]!.id);
    expect(state().notices).toHaveLength(1);
    clock.advance(8000);
    expect(state().notices).toEqual([]);
  });

  test("only a bounded number of our own answers are remembered, oldest first", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    // Answer far more approvals than the limit, each as the winner (so nothing ever clears them).
    const total = 120;
    for (let i = 0; i < total; i++) {
      server.request(server.last, 1000 + i, "session/request_permission", params(`bulk-${i}`));
      await tick();
      c.answerApproval(state().approvals[0]!.request, { outcome: "selected", optionId: "allow-once" });
      await tick();
    }
    // The newest answer is still remembered (so a lost race on it is reported)...
    server.push(server.last, "session/update", resolved(`bulk-${total - 1}`, "answered", "reject-once"));
    await tick();
    expect(state().notices.some((n) => n.text.includes("not used"))).toBe(true);
    // ...and the oldest was forgotten (nothing to report: we no longer know we answered).
    const before = state().notices.length;
    server.push(server.last, "session/update", resolved("bulk-0", "answered", "reject-once"));
    await tick();
    expect(state().notices.length).toBe(before);
  });

  test("an approval we never saw produces no notice", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    server.push(server.last, "session/update", resolved("unknown", "answered", "allow-once"));
    await tick();
    expect(state().notices).toEqual([]);
  });

  test("a question keeps its tool name, so the dialog can tell it from a permission", async () => {
    const { c, server, state } = rig(); c.start();
    await server.connect([SESSION]);
    server.request(server.last, 9, "session/request_permission", {
      sessionId: "s1", toolCall: { toolCallId: "ask_user", title: "Which colour?", kind: "other", _meta: { toolName: "ask_user" } },
      options: [{ optionId: "opt-0", name: "Red", kind: "allow_once" }], _meta: { approvalId: "appr-9" },
    });
    await tick();
    expect(state().approvals[0]!.request.toolName).toBe("ask_user");
  });
});

describe("signing in and out", () => {
  const ENABLED: Probe[] = ["enabled"];

  async function connectedWithLogin(logins: LoginResult[] = []) {
    const a = fakeAuth(ENABLED, logins);
    const r = rig(null, a.api); r.c.start();
    await r.server.connect([SESSION]);
    return { ...r, auth: a };
  }

  test("a connected server with login is noticed, so 'Sign out' can be offered", async () => {
    const { state } = await connectedWithLogin();
    await tick();
    expect(state().loginEnabled).toBe(true);
  });

  test("a connected server without login is noticed too", async () => {
    const r = rig(null, fakeAuth(["disabled"]).api); r.c.start();
    await r.server.connect([SESSION]);
    await tick();
    expect(r.state().loginEnabled).toBe(false);
  });

  test("a successful sign-in reconnects at once", async () => {
    const { c, server, state } = rig(null, fakeAuth(["enabled"], [{ kind: "ok" }]).api); c.start();
    server.last.handlers.onClose(1006, "");
    await tick();
    expect(state().status.kind).toBe("login_required");
    const before = server.sockets.length;
    expect(await c.signIn("alice", "pw")).toEqual({ kind: "ok" });
    expect(server.sockets.length).toBe(before + 1);
    expect(state().status.kind).toBe("connecting");
  });

  test("a failed sign-in keeps the form up and does not reconnect", async () => {
    const { c, server, state } = rig(null, fakeAuth(["enabled"], [{ kind: "invalid" }]).api); c.start();
    server.last.handlers.onClose(1006, "");
    await tick();
    const before = server.sockets.length;
    expect(await c.signIn("alice", "wrong")).toEqual({ kind: "invalid" });
    expect(server.sockets.length).toBe(before);
    expect(state().status.kind).toBe("login_required");
  });

  test("the password is handed to the login call and kept nowhere in the state", async () => {
    const { c, server, state } = rig(null, fakeAuth(["enabled"], [{ kind: "invalid" }]).api); c.start();
    server.last.handlers.onClose(1006, "");
    await tick();
    await c.signIn("alice", "hunter2-SECRET");
    expect(JSON.stringify(state())).not.toContain("hunter2-SECRET");
  });

  test("with no auth api, signing in reports that it is not possible", async () => {
    const { c } = rig();
    expect(await c.signIn("a", "b")).toEqual({ kind: "disabled" });
  });

  test("when the session ends, the previous user's data is gone from the page", async () => {
    const { c, server, state } = await connectedWithLogin();
    const l = c.load("s1"); await tick();
    server.answer(server.last, "session/load", {});
    await l;
    server.push(server.last, "session/update", chunk("s1", "PRIVATE-TRANSCRIPT"));
    server.request(server.last, 5, "session/request_permission", {
      sessionId: "s1", toolCall: { toolCallId: "c", title: "SECRET-COMMAND", kind: "execute", _meta: { toolName: "shell_exec" } },
      options: [{ optionId: "allow-once", name: "Allow once", kind: "allow_once" }], _meta: { approvalId: "appr-x" },
    });
    await tick();
    expect(JSON.stringify(state())).toContain("PRIVATE-TRANSCRIPT");

    server.last.handlers.onClose(CLOSE_SESSION_ENDED, "session ended");
    const after = JSON.stringify(state());
    expect(after).not.toContain("PRIVATE-TRANSCRIPT");
    expect(after).not.toContain("SECRET-COMMAND");
    expect(state().app.sessions).toEqual([]);
    expect(state().approvals).toEqual([]);
    expect(state().app.activeId).toBeNull();
  });

  test("signing out ends the session at the server and shows the form, with nothing left behind", async () => {
    const { c, server, state, auth } = await connectedWithLogin();
    const l = c.load("s1"); await tick();
    server.answer(server.last, "session/load", {});
    await l;
    server.push(server.last, "session/update", chunk("s1", "PRIVATE"));
    await c.signOut();
    expect(auth.calls.logout).toBe(1);
    expect(state().status).toEqual({ kind: "login_required", reason: "signed_out" });
    expect(JSON.stringify(state())).not.toContain("PRIVATE");
  });

  test("signing out does not reconnect, even though the server then closes the socket", async () => {
    const { c, server, clock, state } = await connectedWithLogin();
    const sockets = server.sockets.length;
    await c.signOut();
    // The server closes the socket of a revoked session; that must not be taken
    // for an expiry or a network drop.
    server.sockets[0]!.handlers.onClose(CLOSE_SESSION_ENDED, "session ended");
    clock.advance(60_000);
    expect(server.sockets.length).toBe(sockets);
    expect(state().status).toEqual({ kind: "login_required", reason: "signed_out" });
  });

  test("a question still waiting when the user signs out is dropped and does not come back after the next sign-in", async () => {
    const { c, server, state } = await connectedWithLogin([{ kind: "ok" }]);
    server.request(server.last, 5, "session/request_permission", {
      sessionId: "s1", toolCall: { toolCallId: "c", title: "t", kind: "execute", _meta: { toolName: "shell_exec" } },
      options: [{ optionId: "allow-once", name: "Allow once", kind: "allow_once" }], _meta: { approvalId: "appr-w" },
    });
    await tick();
    expect(state().approvals).toHaveLength(1);
    await c.signOut();
    expect(state().approvals).toEqual([]);
    await c.signIn("bob", "pw");
    expect(state().approvals).toEqual([]);
  });

  test("signing out closes the client so nothing more can be sent on the old socket", async () => {
    const { c, server } = await connectedWithLogin();
    const sent = server.last.sent.length;
    await c.signOut();
    c.stop("s1");
    await c.send("s1", "late message");
    expect(server.last.sent.length).toBe(sent);
  });

  test("answers given to the previous user's questions cannot leak to the next user", async () => {
    const { c, server, state } = await connectedWithLogin([{ kind: "ok" }]);
    server.request(server.last, 5, "session/request_permission", {
      sessionId: "s1", toolCall: { toolCallId: "c", title: "t", kind: "execute", _meta: { toolName: "shell_exec" } },
      options: [{ optionId: "allow-once", name: "Allow once", kind: "allow_once" }], _meta: { approvalId: "appr-x" },
    });
    await tick();
    c.answerApproval(state().approvals[0]!.request, { outcome: "selected", optionId: "allow-once" });
    await tick();
    await c.signOut();
    // A new person signs in; the old answer must not produce a notice for them.
    await c.signIn("bob", "pw");
    await server.connect([SESSION]);
    server.push(server.last, "session/update", {
      sessionId: "s1", update: { sessionUpdate: "session_info_update" },
      _meta: { permissionResolved: { approvalId: "appr-x", outcome: "answered", optionId: "reject-once" } },
    });
    await tick();
    expect(state().notices).toEqual([]);
  });

  test("signing out with no auth api does nothing", async () => {
    const { c, state } = rig();
    await c.signOut();
    expect(state().status.kind).toBe("connecting");
  });

  test("select switches to an already-open session without reloading, and closeTab closes it", async () => {
    const { c, server, state } = rig();
    c.start();
    await server.connect([
      SESSION,
      { sessionId: "s2", title: "Second", cwd: "/tmp", updatedAt: "2025-01-01T00:00:00Z" },
    ]);

    c.select("s1");
    await tick();
    c.select("s2");
    await tick();
    expect(state().app.openOrder).toEqual(["s1", "s2"]);
    expect(state().app.activeId).toBe("s2");

    const loadsBefore = server.last.sent.filter((m) => m.method === "session/load").length;
    c.select("s1");
    await tick();
    const loadsAfter = server.last.sent.filter((m) => m.method === "session/load").length;
    expect(state().app.activeId).toBe("s1");
    expect(loadsAfter).toBe(loadsBefore);

    c.closeTab("s1");
    expect(state().app.openOrder).toEqual(["s2"]);
    expect(state().app.activeId).toBe("s2");
    expect(state().app.sessions.map((s) => s.id)).toEqual(["s1", "s2"]);
  });

});

describe("session polling", () => {
  const active = { ...SESSION, _meta: { active: true } };

  test("refresh restores server-owned work and reconciles the final answer without resending", async () => {
    const { c, server, clock, state } = rig();
    c.start();
    await server.connect([{ ...SESSION, _meta: { active: true, running: true } }]);
    server.answer(server.last, "session/load", {});
    await tick();
    expect(state().app.open.s1?.busy).toBe(true);
    server.push(server.last, "session/update", chunk("s1", "tail"));
    clock.advance(10_000);
    server.answer(server.last, "session/list", { sessions: [{ ...SESSION, _meta: { active: true, running: false } }] });
    await tick();
    expect(server.last.sent.filter(m => m.method === "session/load")).toHaveLength(2);
    server.answer(server.last, "session/load", {});
    server.push(server.last, "session/update", chunk("s1", "whole answer including tail"));
    await tick();
    expect(state().app.open.s1?.busy).toBe(false);
    expect(state().app.open.s1?.items).toHaveLength(1);
    expect(state().app.open.s1?.items[0]).toMatchObject({ text: "whole answer including tail" });
    expect(server.last.sent.some(m => m.method === "session/prompt")).toBe(false);
    c.dispose();
  });

  test("hidden pages pause polling and visible pages refresh immediately", async () => {
    const previous = Object.getOwnPropertyDescriptor(globalThis, "document");
    const page = Object.assign(new EventTarget(), { visibilityState: "hidden" });
    Object.defineProperty(globalThis, "document", { configurable: true, value: page });
    const { c, server, clock } = rig();
    try {
      c.start();
      await server.connect([]);
      const lists = () => server.last.sent.filter(m => m.method === "session/list").length;
      clock.advance(20_000);
      expect(lists()).toBe(1);
      page.visibilityState = "visible";
      page.dispatchEvent(new Event("visibilitychange"));
      await tick();
      expect(lists()).toBe(2);
      server.answer(server.last, "session/list", { sessions: [] });
      await tick();
      c.dispose();
      page.dispatchEvent(new Event("visibilitychange"));
      clock.advance(20_000);
      expect(lists()).toBe(2);
    } finally {
      if (previous) Object.defineProperty(globalThis, "document", previous);
      else Reflect.deleteProperty(globalThis, "document");
    }
  });

  test("shares pending polls and ignores an old response after the tab closes", async () => {
    const { c, server, clock, state } = rig();
    c.start();
    await server.connect([active]);
    server.answer(server.last, "session/load", {});
    await tick();
    clock.advance(20_000);
    const lists = server.last.sent.filter(m => m.method === "session/list");
    expect(lists).toHaveLength(2);
    expect(lists[1].params._meta["cc.leafai/sessionPoll"]).toBe(true);
    c.closeTab("s1");
    server.answer(server.last, "session/close", {});
    await tick();
    server.answer(server.last, "session/list", { sessions: [active] });
    await tick();
    expect(state().app.openOrder).toEqual([]);
    c.dispose();
    expect(clock.pending).toBe(0);
  });

  test("a delegation is opened only on request and closing its tab leaves it running", async () => {
    const { c, server, state } = rig();
    c.start();
    const child = { ...SESSION, sessionId: "s1-1", title: "Delegation", _meta: { active: true, delegate: true } };
    await server.connect([active, child]);
    const sent = (method: string) => server.last.sent.filter(m => m.method === method);
    expect(sent("session/load").map(m => m.params.sessionId)).toEqual(["s1"]);

    c.select("s1-1");
    await tick();
    expect(state().app.openOrder).toContain("s1-1");

    c.closeTab("s1-1");
    await tick();
    expect(state().app.openOrder).not.toContain("s1-1");
    expect(sent("session/close")).toHaveLength(0);
    c.dispose();
  });

  test("a failed background load can retry and a remote close leaves the saved session listed", async () => {
    const { c, server, clock, state } = rig();
    c.start();
    await server.connect([active]);
    const load = server.last.sent.find(m => m.method === "session/load");
    expect(load.params._meta["cc.leafai/activeOnly"]).toBe(true);
    server.last.handlers.onMessage(JSON.stringify({
      jsonrpc: "2.0", id: load.id, error: { code: -32602, message: "session not found" },
    }));
    await tick();
    expect(state().app.openOrder).toEqual([]);
    expect(state().error).toBeNull();
    clock.advance(10_000);
    server.answer(server.last, "session/list", { sessions: [active] });
    await tick();
    server.answer(server.last, "session/load", {});
    await tick();
    expect(state().app.openOrder).toEqual(["s1"]);
    clock.advance(10_000);
    server.answer(server.last, "session/list", { sessions: [{ ...SESSION, _meta: { active: false } }] });
    await tick();
    expect(state().app.openOrder).toEqual([]);
    expect(state().app.sessions.map(s => s.id)).toEqual(["s1"]);
    expect(server.last.sent.some(m => m.method === "session/close")).toBe(false);
  });

  test("remote close falls back to neighbor tab and ignores late session/load replies", async () => {
    const { c, server, clock, state } = rig();
    const s1 = { ...active, sessionId: "s1", title: "One", updatedAt: "2026-10-03T00:00:00Z" };
    const s2 = { ...active, sessionId: "s2", title: "Two", updatedAt: "2026-10-02T00:00:00Z" };
    const s3 = { ...active, sessionId: "s3", title: "Three", updatedAt: "2026-10-01T00:00:00Z" };
    c.start();
    await server.connect([s1, s2, s3]);
    const loads = server.last.sent.filter(m => m.method === "session/load");
    expect(loads.map(m => m.params.sessionId)).toEqual(["s1", "s2", "s3"]);
    const s2Load = loads.find(m => m.params.sessionId === "s2")!;

    // Answer s1 and s3, leaving s2's load in flight.
    for (const m of loads.filter(m => m.params.sessionId !== "s2")) {
      server.last.handlers.onMessage(JSON.stringify({ jsonrpc: "2.0", id: m.id, result: {} }));
    }
    await tick();

    c.select("s2");
    expect(state().app.activeId).toBe("s2");
    expect(state().app.openOrder).toEqual(["s1", "s2", "s3"]);

    // Remote poll marks s2 inactive while its session/load is still pending.
    clock.advance(10_000);
    await tick();
    server.answer(server.last, "session/list", {
      sessions: [
        s1,
        { ...s2, _meta: { active: false } },
        s3,
      ],
    });
    await tick();

    expect(state().app.openOrder).toEqual(["s1", "s3"]);
    expect(state().app.activeId).toBe("s3");

    // Late session/load reply for s2 must not reopen s2 or steal activeId.
    server.last.handlers.onMessage(JSON.stringify({ jsonrpc: "2.0", id: s2Load.id, result: {} }));
    await tick();

    expect(state().app.openOrder).toEqual(["s1", "s3"]);
    expect(state().app.activeId).toBe("s3");
    expect(state().app.open.s2).toBeUndefined();
  });

  test("reconnect restores each live tab once and preserves the selected tab", async () => {
    const { c, server, clock, state } = rig();
    const rows = [active, { ...active, sessionId: "s2" }];
    c.start();
    await server.connect(rows);
    c.select("s2");
    server.last.handlers.onClose(1006, "");
    clock.advance(500);
    await server.connect(rows);
    clock.advance(10_000);
    server.answer(server.last, "session/list", { sessions: [active, { ...rows[1], title: "Updated" }] });
    await tick();
    expect(server.last.sent.filter(m => m.method === "session/load").map(m => m.params.sessionId)).toEqual(["s1", "s2"]);
    expect(state().app.activeId).toBe("s2");
    expect(state().app.open.s2?.title).toBe("Updated");
  });

  test("auto-opens all active sessions on connect without stealing focus from the first", async () => {
    const { c, server, state } = rig();
    c.start();
    await server.connect([
      { sessionId: "older", title: "Older", cwd: "/p", updatedAt: "2026-10-01T00:00:00Z", _meta: { active: true } },
      { sessionId: "newer", title: "Newer", cwd: "/p", updatedAt: "2026-10-08T00:00:00Z", _meta: { active: true } },
      { sessionId: "idle", title: "Idle", cwd: "/p", updatedAt: "2026-10-09T00:00:00Z", _meta: { active: false } },
    ]);
    await tick();

    const loads = server.last.sent.filter((m) => m.method === "session/load").map((m) => m.params.sessionId);
    expect(loads).toEqual(["newer", "older"]);
    expect(state().app.openOrder).toEqual(["newer", "older"]);
    expect(state().app.activeId).toBe("newer");
  });

  test("poll opens sessions newly opened elsewhere without stealing focus, and skips closing tabs", async () => {
    const { c, server, clock, state } = rig();
    c.start();
    await server.connect([
      { sessionId: "s1", title: "Web", cwd: "/p", updatedAt: "2026-10-08T00:00:00Z", _meta: { active: true } },
    ]);
    await tick();
    expect(state().app.activeId).toBe("s1");

    // A session opened through Zulip shows up on the next poll and opens in the background.
    clock.advance(10_000);
    await tick();
    server.answer(server.last, "session/list", {
      sessions: [
        { sessionId: "s1", title: "Web", cwd: "/p", updatedAt: "2026-10-08T00:00:00Z", _meta: { active: true } },
        { sessionId: "z1", title: "Zulip", cwd: "/z", updatedAt: "2026-10-09T00:00:00Z", _meta: { active: true } },
      ],
    });
    await tick();

    expect(state().app.openOrder).toEqual(["s1", "z1"]);
    expect(state().app.activeId).toBe("s1");

    // Closing a tab does not reopen it while session/close is still in flight.
    c.closeTab("z1");
    clock.advance(10_000);
    await tick();
    server.answer(server.last, "session/list", {
      sessions: [
        { sessionId: "s1", title: "Web", cwd: "/p", updatedAt: "2026-10-08T00:00:00Z", _meta: { active: true } },
        { sessionId: "z1", title: "Zulip", cwd: "/z", updatedAt: "2026-10-09T00:00:00Z", _meta: { active: true } },
      ],
    });
    await tick();
    expect(state().app.openOrder).toEqual(["s1"]);
  });
});
