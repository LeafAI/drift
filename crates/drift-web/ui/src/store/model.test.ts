import { describe, expect, test } from "bun:test";
import type { SessionUpdate } from "../acp/types";
import {
  addLocalUserMessage, applyToSession, applyUpdate, beginReplay, emptyApp, endReplay, newSession,
  activateSession, closeTab, openSession, removeSession, setBusy, setModes, setSessionList,
} from "./model";

const T = 1000;
const fold = (updates: SessionUpdate[], s = newSession("s")) => updates.reduce((acc, u) => applyUpdate(acc, u, T), s);
const chunk = (text: string): SessionUpdate => ({ kind: "agent_chunk", text });
const call = (id: string, status: "in_progress" | "completed" = "in_progress"): SessionUpdate =>
  ({ kind: "tool_call", id, title: "file_edit", toolKind: "edit", status, rawInput: { path: "/p" } });
const done = (id: string, extra: Partial<Extract<SessionUpdate, { kind: "tool_call_update" }>> = {}): SessionUpdate =>
  ({ kind: "tool_call_update", id, status: "completed", ...extra });

describe("streaming text", () => {
  test("chunks of one reply are one message", () => {
    const s = fold([chunk("Hel"), chunk("lo "), chunk("world")]);
    expect(s.items).toHaveLength(1);
    expect(s.items[0]).toMatchObject({ kind: "assistant", text: "Hello world" });
  });

  test("text after a tool call is a new message, so the transcript keeps its order", () => {
    const s = fold([chunk("before"), call("c1"), chunk("after")]);
    expect(s.items.map((i) => i.kind)).toEqual(["assistant", "tool", "assistant"]);
    expect((s.items[2] as any).text).toBe("after");
  });

  test("thoughts accumulate separately from the answer in the same message", () => {
    const s = fold([{ kind: "thought_chunk", text: "hmm " }, { kind: "thought_chunk", text: "ok" }, chunk("answer")]);
    expect(s.items).toHaveLength(1);
    expect(s.items[0]).toMatchObject({ thought: "hmm ok", text: "answer" });
  });

  test("consecutive user chunks are one message; a reply splits two prompts", () => {
    const s = fold([{ kind: "user_chunk", text: "a" }, { kind: "user_chunk", text: "b" }, chunk("r"), { kind: "user_chunk", text: "c" }]);
    expect(s.items.map((i) => (i.kind === "user" ? i.text : i.kind))).toEqual(["ab", "assistant", "c"]);
  });

  test("every item gets a unique stable key", () => {
    const s = fold([{ kind: "user_chunk", text: "q" }, chunk("a"), call("c1"), chunk("b")]);
    const keys = s.items.map((i) => i.key);
    expect(new Set(keys).size).toBe(keys.length);
    // Growing the last message must not change its key (React would remount it).
    const grown = applyUpdate(s, chunk("more"), T);
    expect(grown.items.at(-1)!.key).toBe(s.items.at(-1)!.key);
  });
});

describe("calls made by a script", () => {
  const inner = (id: string, parentId: string): SessionUpdate =>
    ({ kind: "tool_call", id, title: "file_write", toolKind: "edit", status: "in_progress", parentId });

  test("an inner call is its own row and remembers which script call it came from", () => {
    const s = fold([call("s"), inner("s.1", "s"), done("s.1", { parentId: "s" }), done("s")]);
    expect(s.tools["s.1"]).toMatchObject({ status: "completed", parentId: "s" });
    expect(s.tools["s"]!.parentId).toBeUndefined();
    expect(s.items.filter((i) => i.kind === "tool").map((i) => (i as any).id)).toEqual(["s", "s.1"]);
  });

  test("the parent survives an update that does not repeat it", () => {
    const s = fold([inner("s.1", "s"), done("s.1")]);
    expect(s.tools["s.1"]!.parentId).toBe("s");
  });

  test("a diff on an inner call is kept like any other", () => {
    const diff = { type: "diff" as const, path: "/p/f", oldText: "a", newText: "b" };
    const s = fold([inner("s.1", "s"), done("s.1", { parentId: "s", content: [diff] })]);
    expect(s.tools["s.1"]!.content).toEqual([diff]);
  });

  test("replaying history over a live view does not add a second row for an inner call", () => {
    const s = fold([inner("s.1", "s"), done("s.1", { parentId: "s" }), inner("s.1", "s")]);
    expect(s.items.filter((i) => i.kind === "tool")).toHaveLength(1);
    expect(s.tools["s.1"]!.status).toBe("completed");
  });
});

describe("tool calls", () => {
  test("a call and its completion are one row, in order", () => {
    const s = fold([call("c1"), done("c1", { content: [{ type: "text", text: "ok" }], rawOutput: "{}" })]);
    expect(s.items).toHaveLength(1);
    expect(s.tools["c1"]).toMatchObject({ status: "completed", title: "file_edit", startedAt: T, output: "{}" });
    expect(s.tools["c1"]!.content).toEqual([{ type: "text", text: "ok" }]);
  });

  test("an update for a call never announced still shows up, once", () => {
    const s = fold([done("late"), done("late")]);
    expect(s.items).toHaveLength(1);
    expect(s.tools["late"]!.status).toBe("completed");
  });

  test("the input from the announcement survives the completion", () => {
    const s = fold([call("c1"), done("c1")]);
    expect(s.tools["c1"]!.input).toEqual({ path: "/p" });
  });

  test("an update with no content does not erase content already shown", () => {
    const s = fold([call("c1"), done("c1", { content: [{ type: "diff", path: "/p", newText: "x" }] }), { kind: "tool_call_update", id: "c1", status: "completed" }]);
    expect(s.tools["c1"]!.content).toHaveLength(1);
  });

  test("a too-large note is kept", () => {
    const s = fold([call("c1"), done("c1", { truncation: { path: "/p", oldBytes: null, newBytes: 9 } })]);
    expect(s.tools["c1"]!.truncation).toEqual({ path: "/p", oldBytes: null, newBytes: 9 });
  });

  test("parallel calls are tracked independently", () => {
    const s = fold([call("a"), call("b"), done("b"), done("a", { rawOutput: "A" })]);
    expect(s.items).toHaveLength(2);
    expect(s.tools["a"]!.output).toBe("A");
    expect(s.tools["b"]!.output).toBeUndefined();
  });
});

describe("replay is idempotent", () => {
  const history: SessionUpdate[] = [
    { kind: "user_chunk", text: "do it" }, chunk("sure"), call("c1"),
    done("c1", { content: [{ type: "diff", path: "/p", oldText: "a", newText: "b" }] }), chunk("done"),
  ];

  test("replaying the same tool events over a live transcript adds no second row and loses no result", () => {
    const live = fold(history);
    const again = fold([call("c1"), done("c1")], live); // a replayed announcement + completion
    expect(again.items.filter((i) => i.kind === "tool")).toHaveLength(1);
    expect(again.tools["c1"]!.status).toBe("completed");
    expect(again.tools["c1"]!.content).toHaveLength(1);
  });

  test("a replayed 'in_progress' announcement never un-completes a finished call", () => {
    const s = fold([call("c1"), done("c1"), call("c1", "in_progress")]);
    expect(s.tools["c1"]!.status).toBe("completed");
  });

  test("beginReplay starts from a clean transcript, so loading twice does not duplicate messages", () => {
    let app = openSession(setSessionList(emptyApp, [{ id: "s", title: "T", cwd: "", updatedAt: "" }]), "s");
    for (let round = 0; round < 3; round++) {
      app = beginReplay(app, "s");
      for (const u of history) app = applyToSession(app, "s", u, T);
      app = endReplay(app, "s");
    }
    const s = app.open["s"]!;
    expect(s.items.map((i) => i.kind)).toEqual(["user", "assistant", "tool", "assistant"]);
    expect(s.replaying).toBe(false);
  });

  test("beginReplay keeps what the server told us about modes and commands, drops the transcript", () => {
    let app = openSession(emptyApp, "s");
    app = setModes(app, "s", { current: "ask", available: [{ id: "ask", name: "Ask", description: "" }] });
    app = applyToSession(app, "s", { kind: "commands", commands: [{ name: "compact", description: "" }] }, T);
    app = applyToSession(app, "s", chunk("old"), T);
    app = beginReplay(app, "s");
    const s = app.open["s"]!;
    expect(s.items).toEqual([]);
    expect(s.modes?.current).toBe("ask");
    expect(s.commands).toHaveLength(1);
    expect(s.replaying).toBe(true);
  });
});

describe("session-level updates", () => {
  test("mode changes update the current mode only when modes are known", () => {
    expect(applyUpdate(newSession("s"), { kind: "mode", modeId: "plan" }, T).modes).toBeNull();
    const s = { ...newSession("s"), modes: { current: "ask", available: [] } };
    expect(applyUpdate(s, { kind: "mode", modeId: "plan" }, T).modes?.current).toBe("plan");
  });

  test("a blank title does not wipe a real one", () => {
    const s = { ...newSession("s"), title: "Real" };
    expect(applyUpdate(s, { kind: "title", title: "   " }, T).title).toBe("Real");
    expect(applyUpdate(s, { kind: "title", title: "New" }, T).title).toBe("New");
  });

  test("a title update also renames the session in the sidebar", () => {
    let app = setSessionList(emptyApp, [{ id: "s", title: "Old", cwd: "", updatedAt: "" }]);
    app = openSession(app, "s");
    app = applyToSession(app, "s", { kind: "title", title: "Renamed" }, T);
    expect(app.sessions[0]!.title).toBe("Renamed");
    expect(app.open["s"]!.title).toBe("Renamed");
  });

  test("usage replaces the previous reading", () => {
    const s = fold([{ kind: "usage", used: 1, size: 10 }, { kind: "usage", used: 5, size: 10 }]);
    expect(s.usage).toEqual({ used: 5, size: 10 });
  });

  test("an update for a session that is not open is ignored", () => {
    expect(applyToSession(emptyApp, "nope", chunk("x"), T)).toBe(emptyApp);
  });

  test("a settled approval is recorded at the app level, keyed by its id", () => {
    const app = applyToSession(emptyApp, "s", { kind: "permission_resolved", resolved: { approvalId: "appr-1", outcome: "answered", optionId: "allow-once" } }, T);
    expect(app.approvalsSettled["appr-1"]).toMatchObject({ outcome: "answered", optionId: "allow-once" });
  });
});

describe("sidebar and local actions", () => {
  test("sessions are listed newest first, regardless of arrival order", () => {
    const app = setSessionList(emptyApp, [
      { id: "old", title: "o", cwd: "", updatedAt: "2026-01-01T00:00:00Z" },
      { id: "new", title: "n", cwd: "", updatedAt: "2026-10-01T00:00:00Z" },
      { id: "none", title: "x", cwd: "", updatedAt: "" },
    ]);
    expect(app.sessions.map((s) => s.id)).toEqual(["new", "old", "none"]);
  });

  test("a locally sent message appears immediately and is not mistaken for an assistant chunk", () => {
    let app = openSession(emptyApp, "s");
    app = addLocalUserMessage(app, "s", "hello");
    expect(app.open["s"]!.items[0]).toMatchObject({ kind: "user", text: "hello" });
    app = applyToSession(app, "s", chunk("hi"), T);
    expect(app.open["s"]!.items.map((i) => i.kind)).toEqual(["user", "assistant"]);
  });

  test("busy toggles and removing a session clears it from everywhere", () => {
    let app = openSession(setSessionList(emptyApp, [{ id: "s", title: "t", cwd: "", updatedAt: "" }]), "s");
    app = setBusy(app, "s", true);
    expect(app.open["s"]!.busy).toBe(true);
    app = removeSession(app, "s");
    expect(app.sessions).toEqual([]);
    expect(app.open["s"]).toBeUndefined();
    expect(app.activeId).toBeNull();
  });

  test("state is never mutated in place", () => {
    const before = openSession(emptyApp, "s");
    const frozen = JSON.stringify(before);
    applyToSession(before, "s", chunk("x"), T);
    setBusy(before, "s", true);
    expect(JSON.stringify(before)).toBe(frozen);
  });

  test("openOrder tracks open tabs and activateSession switches without replaying", () => {
    let app = openSession(emptyApp, "a", "Alpha");
    app = applyToSession(app, "a", chunk("from a"), T);
    app = openSession(app, "b", "Beta");
    expect(app.openOrder).toEqual(["a", "b"]);
    expect(app.activeId).toBe("b");

    app = activateSession(app, "a");
    expect(app.activeId).toBe("a");
    expect(app.openOrder).toEqual(["a", "b"]);
    expect(app.open["a"]!.items).toHaveLength(1);
  });

  test("closeTab removes the tab and selects an adjacent tab without deleting the session", () => {
    let app = setSessionList(emptyApp, [
      { id: "a", title: "Alpha", cwd: "", updatedAt: "2" },
      { id: "b", title: "Beta", cwd: "", updatedAt: "1" },
    ]);
    app = openSession(app, "a");
    app = openSession(app, "b");
    app = closeTab(app, "b");
    expect(app.openOrder).toEqual(["a"]);
    expect(app.open["b"]).toBeUndefined();
    expect(app.activeId).toBe("a");
    expect(app.sessions).toHaveLength(2);

    app = closeTab(app, "a");
    expect(app.openOrder).toEqual([]);
    expect(app.activeId).toBeNull();
  });
});
