import { describe, expect, test } from "bun:test";
import { INTERNAL_ERROR, METHOD_NOT_FOUND, RpcConnection, RpcError, type RpcHandlers } from "./rpc";

function rig(overrides: Partial<RpcHandlers> = {}) {
  const sent: any[] = [];
  const notes: Array<[string, unknown]> = [];
  const malformed: string[] = [];
  const conn = new RpcConnection((t) => sent.push(JSON.parse(t)), {
    onNotification: (m, p) => notes.push([m, p]),
    onMalformed: (_t, why) => malformed.push(why),
    ...overrides,
  });
  return { conn, sent, notes, malformed };
}

describe("requests", () => {
  test("a request is sent with an id and resolves with the matching result", async () => {
    const { conn, sent } = rig();
    const p = conn.request("session/list", { a: 1 });
    expect(sent[0]).toMatchObject({ jsonrpc: "2.0", method: "session/list", params: { a: 1 } });
    conn.receive(JSON.stringify({ jsonrpc: "2.0", id: sent[0].id, result: { ok: true } }));
    expect(await p).toEqual({ ok: true });
  });

  test("ids are distinct and replies are matched by id, in any order", async () => {
    const { conn, sent } = rig();
    const a = conn.request("a");
    const b = conn.request("b");
    expect(sent[0].id).not.toBe(sent[1].id);
    conn.receive(JSON.stringify({ id: sent[1].id, result: "B" }));
    conn.receive(JSON.stringify({ id: sent[0].id, result: "A" }));
    expect(await a).toBe("A");
    expect(await b).toBe("B");
  });

  test("an error reply rejects with its code and message", async () => {
    const { conn, sent } = rig();
    const p = conn.request("session/load");
    conn.receive(JSON.stringify({ id: sent[0].id, error: { code: -32602, message: "session not found", data: { x: 1 } } }));
    const e = await p.catch((x) => x);
    expect(e).toBeInstanceOf(RpcError);
    expect(e).toMatchObject({ code: -32602, message: "session not found", data: { x: 1 } });
  });

  test("an error reply with no usable fields still rejects", async () => {
    const { conn, sent } = rig();
    const p = conn.request("m");
    conn.receive(JSON.stringify({ id: sent[0].id, error: {} }));
    const e = (await p.catch((x) => x)) as RpcError;
    expect(e.code).toBe(INTERNAL_ERROR);
    expect(e.message).toContain("m");
  });

  test("a reply to an unknown id is ignored, not an error", () => {
    const { conn, malformed } = rig();
    conn.receive(JSON.stringify({ id: 999, result: 1 }));
    expect(malformed).toEqual([]);
  });

  test("a reply is settled once; a duplicate does nothing", async () => {
    const { conn, sent } = rig();
    const p = conn.request("m");
    conn.receive(JSON.stringify({ id: sent[0].id, result: 1 }));
    conn.receive(JSON.stringify({ id: sent[0].id, result: 2 }));
    expect(await p).toBe(1);
  });

  test("a throwing send rejects that request and leaves nothing pending", async () => {
    const conn = new RpcConnection(() => { throw new Error("socket not open"); }, { onNotification() {} });
    await expect(conn.request("m")).rejects.toThrow("socket not open");
    conn.close(new Error("later"));
  });
});

describe("notifications", () => {
  test("a notification reaches the handler with its params", () => {
    const { conn, notes } = rig();
    conn.receive(JSON.stringify({ jsonrpc: "2.0", method: "session/update", params: { sessionId: "s" } }));
    expect(notes).toEqual([["session/update", { sessionId: "s" }]]);
  });

  test("a null id still counts as a notification", () => {
    const { conn, notes } = rig();
    conn.receive(JSON.stringify({ method: "x", id: null, params: 1 }));
    expect(notes).toEqual([["x", 1]]);
  });

  test("notify sends a frame with no id", () => {
    const { conn, sent } = rig();
    conn.notify("session/cancel", { sessionId: "s" });
    expect(sent[0]).toEqual({ jsonrpc: "2.0", method: "session/cancel", params: { sessionId: "s" } });
    expect("id" in sent[0]).toBe(false);
  });
});

describe("requests from the server", () => {
  const settle = () => new Promise((r) => setTimeout(r, 0));

  test("with no handler the server is told 'method not found', not left waiting", async () => {
    const { conn, sent } = rig();
    conn.receive(JSON.stringify({ id: 7, method: "fs/read_text_file", params: {} }));
    await settle();
    expect(sent[0]).toMatchObject({ id: 7, error: { code: METHOD_NOT_FOUND } });
  });

  test("a handler's result is sent back under the request's own id", async () => {
    const { conn, sent } = rig({ onRequest: async (m) => ({ echoed: m }) });
    conn.receive(JSON.stringify({ id: "abc", method: "session/request_permission", params: {} }));
    await settle();
    expect(sent[0]).toEqual({ jsonrpc: "2.0", id: "abc", result: { echoed: "session/request_permission" } });
  });

  test("a handler that throws becomes an error reply, keeping an RpcError's code", async () => {
    const { conn, sent } = rig({
      onRequest: async (m) => {
        if (m === "a") throw new RpcError(-32000, "denied");
        throw new Error("boom");
      },
    });
    conn.receive(JSON.stringify({ id: 1, method: "a" }));
    conn.receive(JSON.stringify({ id: 2, method: "b" }));
    await settle();
    expect(sent.find((s) => s.id === 1)).toMatchObject({ error: { code: -32000, message: "denied" } });
    expect(sent.find((s) => s.id === 2)).toMatchObject({ error: { code: INTERNAL_ERROR, message: "boom" } });
  });
});

describe("tolerance", () => {
  test("garbage is reported and skipped, and later frames still work", async () => {
    const { conn, sent, malformed } = rig();
    const p = conn.request("m");
    conn.receive("not json {");
    conn.receive("[1,2]");
    conn.receive('"a string"');
    conn.receive("{}");
    conn.receive(JSON.stringify({ id: { weird: 1 }, method: "x" }));
    expect(malformed.length).toBe(5);
    conn.receive(JSON.stringify({ id: sent[0].id, result: "fine" }));
    expect(await p).toBe("fine");
  });

  test("an unknown notification method is delivered, not rejected", () => {
    const { conn, notes } = rig();
    conn.receive(JSON.stringify({ method: "some/future_thing", params: { _meta: { x: 1 } } }));
    expect(notes[0]?.[0]).toBe("some/future_thing");
  });
});

describe("closing", () => {
  test("close rejects every outstanding request", async () => {
    const { conn } = rig();
    const a = conn.request("a");
    const b = conn.request("b");
    conn.close(new Error("connection lost"));
    await expect(a).rejects.toThrow("connection lost");
    await expect(b).rejects.toThrow("connection lost");
  });

  test("after close, new requests fail at once and notifications are dropped", async () => {
    const { conn, sent } = rig();
    conn.close(new Error("gone"));
    await expect(conn.request("m")).rejects.toThrow("gone");
    conn.notify("n");
    expect(sent).toEqual([]);
    expect(conn.isClosed).toBe(true);
  });

  test("closing twice keeps the first reason", async () => {
    const { conn } = rig();
    const p = conn.request("m");
    conn.close(new Error("first"));
    conn.close(new Error("second"));
    await expect(p).rejects.toThrow("first");
    await expect(conn.request("again")).rejects.toThrow("first");
  });

  test("a reply that arrives after close does nothing", async () => {
    const { conn, sent } = rig();
    const p = conn.request("m");
    const id = sent[0].id;
    conn.close(new Error("gone"));
    conn.receive(JSON.stringify({ id, result: 1 }));
    await expect(p).rejects.toThrow("gone");
  });
});
