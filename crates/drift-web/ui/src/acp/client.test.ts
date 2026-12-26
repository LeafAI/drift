import { describe, expect, test } from "bun:test";
import { AcpClient, parsePermissionRequest, parseWorkspaceInventory, parseProjectDirResult, parseProjectRecord, type ClientEvents, type PermissionOutcome } from "./client";
import type { SessionUpdate } from "./types";

function rig(overrides: Partial<ClientEvents> = {}) {
  const sent: any[] = [];
  const updates: Array<[string, SessionUpdate]> = [];
  const warnings: string[] = [];
  const client = new AcpClient(
    { send: (t) => sent.push(JSON.parse(t)), close() {} },
    { onUpdate: (s, u) => updates.push([s, u]), onProtocolWarning: (m) => warnings.push(m), ...overrides },
  );
  const reply = (idx: number, result: unknown) => client.receive(JSON.stringify({ jsonrpc: "2.0", id: sent[idx].id, result }));
  return { client, sent, updates, warnings, reply };
}
const settle = () => new Promise((r) => setTimeout(r, 0));

describe("calls", () => {
  test("initialize announces protocol 1 and no client capabilities", async () => {
    const { client, sent, reply } = rig();
    const p = client.initialize();
    expect(sent[0]).toMatchObject({ method: "initialize", params: { protocolVersion: 1, clientCapabilities: {} } });
    reply(0, { protocolVersion: 1 });
    await p;
  });

  test("listSessions parses the real shape", async () => {
    const { client, reply } = rig();
    const p = client.listSessions();
    reply(0, { sessions: [{ sessionId: "1", cwd: "/p", title: "T", updatedAt: "2026-10-08T00:00:00Z" }] });
    expect(await p).toEqual([{ id: "1", title: "T", cwd: "/p", updatedAt: "2026-10-08T00:00:00Z" }]);
  });

  test("newSession returns the id and the modes", async () => {
    const { client, sent, reply } = rig();
    const p = client.newSession("/work");
    expect(sent[0]).toMatchObject({ method: "session/new", params: { cwd: "/work", mcpServers: [] } });
    reply(0, { sessionId: "20261008", modes: { currentModeId: "ask", availableModes: [{ id: "ask", name: "Ask" }] } });
    const s = await p;
    expect(s.id).toBe("20261008");
    expect(s.modes?.current).toBe("ask");
  });

  test("newSession with no session id is an error, not a silent undefined", async () => {
    const { client, reply } = rig();
    const p = client.newSession("/w");
    reply(0, {});
    await expect(p).rejects.toThrow("session id");
  });

  test("loadSession sends the id and cwd and returns the modes", async () => {
    const { client, sent, reply } = rig();
    const p = client.loadSession("abc", "/w");
    expect(sent[0]).toMatchObject({ method: "session/load", params: { sessionId: "abc", cwd: "/w" } });
    reply(0, { modes: { currentModeId: "plan", availableModes: [] } });
    expect((await p).modes?.current).toBe("plan");
  });

  test("prompt sends one text block and resolves with the stop reason", async () => {
    const { client, sent, reply } = rig();
    const p = client.prompt("s", "hello");
    expect(sent[0]).toMatchObject({ method: "session/prompt", params: { sessionId: "s", prompt: [{ type: "text", text: "hello" }], _meta: { "cc.leafai/keepRunning": true } } });
    reply(0, { stopReason: "cancelled" });
    expect(await p).toBe("cancelled");
  });

  test("cancel is a notification, not a request", () => {
    const { client, sent } = rig();
    client.cancel("s");
    expect(sent[0]).toEqual({ jsonrpc: "2.0", method: "session/cancel", params: { sessionId: "s" } });
  });

  test("setMode sends the mode id", async () => {
    const { client, sent, reply } = rig();
    const p = client.setMode("s", "plan");
    expect(sent[0]).toMatchObject({ method: "session/set_mode", params: { sessionId: "s", modeId: "plan" } });
    reply(0, {});
    await p;
  });

  test("a closed transport fails calls and outstanding ones", async () => {
    const { client } = rig();
    const pending = client.listSessions();
    client.closed(new Error("lost"));
    await expect(pending).rejects.toThrow("lost");
    await expect(client.initialize()).rejects.toThrow("lost");
    expect(client.isClosed).toBe(true);
  });
});

describe("inbound updates", () => {
  test("a session/update is parsed and delivered with its session id", () => {
    const { client, updates } = rig();
    client.receive(JSON.stringify({ jsonrpc: "2.0", method: "session/update", params: {
      sessionId: "s1", update: { sessionUpdate: "agent_message_chunk", content: { type: "text", text: "hi" } } } }));
    expect(updates).toEqual([["s1", { kind: "agent_chunk", text: "hi" }]]);
  });

  test("unknown notifications and unknown update kinds are ignored quietly", () => {
    const { client, updates, warnings } = rig();
    client.receive(JSON.stringify({ method: "some/other", params: {} }));
    client.receive(JSON.stringify({ method: "session/update", params: { sessionId: "s", update: { sessionUpdate: "future_kind" } } }));
    expect(updates).toEqual([]);
    expect(warnings).toEqual([]);
  });

  test("a malformed frame is a warning, and the client keeps working", async () => {
    const { client, warnings, sent, reply } = rig();
    client.receive("{{{");
    expect(warnings[0]).toContain("malformed");
    const p = client.listSessions();
    reply(sent.length - 1, { sessions: [] });
    expect(await p).toEqual([]);
  });

  test("the approval notice that rides on a session_info_update arrives as permission_resolved", () => {
    const { client, updates } = rig();
    client.receive(JSON.stringify({ method: "session/update", params: {
      sessionId: "s", update: { sessionUpdate: "session_info_update" },
      _meta: { permissionResolved: { approvalId: "appr-1", outcome: "answered", optionId: "allow-once" } } } }));
    expect(updates[0]![1]).toEqual({ kind: "permission_resolved", resolved: { approvalId: "appr-1", outcome: "answered", optionId: "allow-once" } });
  });
});

describe("permission requests", () => {
  const request = {
    sessionId: "s", toolCall: { toolCallId: "c1", title: "web_fetch requires permission: http:fetch:x", kind: "fetch", rawInput: { url: "http://x" } },
    options: [
      { optionId: "allow-once", name: "Allow once", kind: "allow_once" }, { optionId: "allow-always", name: "Allow always", kind: "allow_always" },
      { optionId: "reject-once", name: "Reject once", kind: "reject_once" }, { optionId: "reject-always", name: "Reject always", kind: "reject_always" } ],
    _meta: { approvalId: "appr-7" },
  };

  test("parses drift's request, including the approval id", () => {
    const r = parsePermissionRequest(request)!;
    expect(r).toMatchObject({ sessionId: "s", toolCallId: "c1", approvalId: "appr-7", toolKind: "fetch" });
    expect(r.options.map((o) => o.optionId)).toEqual(["allow-once", "allow-always", "reject-once", "reject-always"]);
  });

  test("without a handler the server is told the method is unsupported rather than left waiting", async () => {
    const { client, sent } = rig();
    client.receive(JSON.stringify({ id: 9, method: "session/request_permission", params: request }));
    await settle();
    expect(sent[0]).toMatchObject({ id: 9, error: { code: -32601 } });
  });

  test("an answer goes back as a selected outcome under the request's id", async () => {
    const { client, sent } = rig({ onPermissionRequest: async () => ({ outcome: "selected", optionId: "allow-once" }) as PermissionOutcome });
    client.receive(JSON.stringify({ id: 9, method: "session/request_permission", params: request }));
    await settle();
    expect(sent[0]).toEqual({ jsonrpc: "2.0", id: 9, result: { outcome: { outcome: "selected", optionId: "allow-once" } } });
  });

  test("a typed reason is sent in _meta.prompt, the place drift reads it", async () => {
    const { client, sent } = rig({ onPermissionRequest: async () => ({ outcome: "selected", optionId: "reject-once", reason: "  use the other file  " }) });
    client.receive(JSON.stringify({ id: 1, method: "session/request_permission", params: request }));
    await settle();
    expect(sent[0].result).toEqual({ outcome: { outcome: "selected", optionId: "reject-once" }, _meta: { prompt: "use the other file" } });
  });

  test("a blank reason adds no _meta", async () => {
    const { client, sent } = rig({ onPermissionRequest: async () => ({ outcome: "selected", optionId: "reject-once", reason: "   " }) });
    client.receive(JSON.stringify({ id: 1, method: "session/request_permission", params: request }));
    await settle();
    expect("_meta" in sent[0].result).toBe(false);
  });

  test("a cancelled outcome is reported as cancelled", async () => {
    const { client, sent } = rig({ onPermissionRequest: async () => ({ outcome: "cancelled" }) });
    client.receive(JSON.stringify({ id: 1, method: "session/request_permission", params: request }));
    await settle();
    expect(sent[0].result).toEqual({ outcome: { outcome: "cancelled" } });
  });

  test("a malformed request is refused, never answered with a default allow", async () => {
    const { client, sent } = rig({ onPermissionRequest: async () => ({ outcome: "selected", optionId: "allow-once" }) });
    for (const [i, bad] of [{}, { sessionId: "s" }, { sessionId: "s", toolCall: {}, options: [] }, null].entries()) {
      client.receive(JSON.stringify({ id: 100 + i, method: "session/request_permission", params: bad }));
    }
    await settle();
    expect(sent).toHaveLength(4);
    for (const s of sent) expect(s).toMatchObject({ error: { code: -32602 } });
  });

  test("a handler that throws gives the server an error, not an allow", async () => {
    const { client, sent } = rig({ onPermissionRequest: async () => { throw new Error("ui crashed"); } });
    client.receive(JSON.stringify({ id: 1, method: "session/request_permission", params: request }));
    await settle();
    expect(sent[0]).toMatchObject({ id: 1, error: { message: "ui crashed" } });
    expect("result" in sent[0]).toBe(false);
  });
});


describe("workspace integration inventory parsing", () => {
  test("whitelists display fields and excludes secrets from the wire", () => {
    const data = parseWorkspaceInventory({
      scope: "host", secret: "ROOT_SECRET",
      skills: [{ name: "review", source: "plugin", body: "SKILL_SECRET" }],
      mcpServers: [{ name: "github", scope: "global", transport: "stdio", enabled: true,
        toolNames: ["get_pr", null, 123, "list_prs"], auth_header: "HEADER_SECRET", env: { FOO: "ENV_SECRET" } }],
      peers: [{ agent_key: "a1", description: "Saved peer", address: "127.0.0.1", port: 8765,
        tls: false, auth: "github", connected: true, last_used: "2026-12-19", attached_sessions: ["s1", null],
        token: "PEER_SECRET" }],
    });
    expect(data.skills).toEqual([{ name: "review", source: "plugin" }]);
    expect(data.mcpServers[0]?.toolNames).toEqual(["get_pr", "list_prs"]);
    expect(data.peers[0]?.attachedSessions).toEqual(["s1"]);
    expect(data.peers[0]?.connected).toBe(true);
    expect(JSON.stringify(data)).not.toMatch(/SECRET|auth_header|token|env|body/);
  });
  test("rejects malformed inventories and skips invalid array entries", () => {
    expect(() => parseWorkspaceInventory({ scope: "host" })).toThrow("malformed _cc.leafai/workspace/inventory");
    expect(parseWorkspaceInventory({ scope: "project", skills: [42, { name: "x", source: "local" }],
      mcpServers: [{ name: "broken" }], peers: [{ address: "without key" }] })).toEqual({
      scope: "project", warnings: [], skills: [{ name: "x", source: "local" }], mcpServers: [], peers: [],
    });
  });
});


describe("scoped project directory response", () => {
  test("strictly parses directories and strips unexpected server properties", () => {
    const parsed = parseProjectDirResult({root:"/srv/projects",path:"team",entries:[
      {name:"repo",path:"team/repo",token:"SHOULD_NOT_LEAK"},
      {name:"ignored"}, null,
    ],truncated:false,token:"ROOT_SECRET"});
    expect(parsed).toEqual({root:"/srv/projects",path:"team",entries:[{name:"repo",path:"team/repo"}],truncated:false});
    expect(JSON.stringify(parsed)).not.toContain("SECRET");
  });
  test("malformed directory responses are rejected", () => {
    expect(() => parseProjectDirResult({root:"/tmp",entries:[]})).toThrow("malformed _cc.leafai/workspace/project_dirs");
    expect(() => parseProjectDirResult({root:"/tmp",path:"",entries:"x"})).toThrow();
  });
});


describe("project registry response parsing", () => {
  test("strictly parses project records and strips unexpected fields", () => {
    const parsed = parseProjectRecord({
      id: "proj-1",
      owner: "alice",
      canonicalDir: "/srv/alpha",
      name: "Alpha",
      description: "Core repo",
      createdAt: "2026-12-19T00:00:00Z",
      updatedAt: "2026-12-19T01:00:00Z",
      archived: false,
      revision: 3,
      secret: "SHOULD_NOT_LEAK",
    });
    expect(parsed).toEqual({
      id: "proj-1",
      owner: "alice",
      canonicalDir: "/srv/alpha",
      name: "Alpha",
      description: "Core repo",
      createdAt: "2026-12-19T00:00:00Z",
      updatedAt: "2026-12-19T01:00:00Z",
      archived: false,
      revision: 3,
    });
    expect(JSON.stringify(parsed)).not.toContain("SECRET");
  });

  test("rejects malformed project records", () => {
    expect(() => parseProjectRecord({ id: "proj-1" })).toThrow("malformed project record");
    expect(() => parseProjectRecord(null)).toThrow("malformed project record");
  });
});
