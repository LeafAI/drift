import { describe, expect, test } from "bun:test";
import type { SessionUpdate } from "../acp/types";
import {
  addLocalUserMessage, applyToSession, applyUpdate, beginReplay, emptyApp, endReplay, newSession,
  activateSession, closeTab, openSession, removeSession, setBusy, setModes, setSessionList,
  catchUp, lostTrack, prependHistory, reachCheckpoint, setHistory, setHistoryLoading, type AppState, type SessionState,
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

describe("paging back through history", () => {
  const CURSOR = { index: 7, ts: "2026-01-01T00:00:07Z", digest: "d7" };
  const OLDER = { index: 3, ts: "2026-01-01T00:00:03Z", digest: "d3" };
  const user = (text: string): SessionUpdate => ({ kind: "user_chunk", text });
  const thought = (text: string): SessionUpdate => ({ kind: "thought_chunk", text });

  /** An open session `s` showing `updates`, as if they had just been replayed. */
  const showing = (updates: SessionUpdate[], position: { hasMore: boolean; cursor: typeof CURSOR | null } | null = { hasMore: true, cursor: CURSOR }): AppState => {
    let app = setHistory(beginReplay(emptyApp, "s"), "s", position);
    for (const u of updates) app = applyToSession(app, "s", u, T);
    return endReplay(app, "s");
  };
  /** What a transcript looks like, leaving out what legitimately differs between two ways of loading it. */
  const shape = (s: SessionState) => ({
    items: s.items.map(({ key: _key, ...rest }) => rest),
    tools: Object.fromEntries(Object.entries(s.tools).map(([id, { startedAt: _at, ...rest }]) => [id, rest])),
  });

  // A conversation with every kind of seam a page boundary can fall on.
  const CONVERSATION: SessionUpdate[] = [
    user("first"), thought("hmm "), chunk("one "), chunk("two"),
    call("c1"), done("c1", { rawOutput: "r1" }), chunk("after tool"),
    user("second "), user("continued"), thought("t"), chunk("reply"),
    call("c2"), call("c3"), done("c2"), done("c3"), chunk("end"),
  ];

  test("wherever the pages are cut, paging to the start gives what a full replay gives", () => {
    const whole = shape(showing(CONVERSATION, null).open["s"]!);
    for (let first = 0; first <= CONVERSATION.length; first++) {
      for (let second = first; second <= CONVERSATION.length; second++) {
        // Newest part replayed, then two older pages put in front, oldest last.
        let app = showing(CONVERSATION.slice(second));
        app = prependHistory(app, "s", CONVERSATION.slice(first, second), { hasMore: true, cursor: OLDER }, T);
        app = prependHistory(app, "s", CONVERSATION.slice(0, first), { hasMore: false, cursor: null }, T);
        expect(shape(app.open["s"]!)).toEqual(whole);
      }
    }
  });

  test("older items get keys of their own, and what was shown keeps its keys", () => {
    const before = showing([user("new"), chunk("answer"), call("c9")]);
    const shown = before.open["s"]!.items.map((i) => i.key);
    let app = prependHistory(before, "s", [user("old"), chunk("older answer"), call("c1")], { hasMore: true, cursor: OLDER }, T);
    app = prependHistory(app, "s", [user("oldest"), call("c0")], { hasMore: false, cursor: null }, T);
    const keys = app.open["s"]!.items.map((i) => i.key);
    expect(new Set(keys).size).toBe(keys.length);
    expect(keys.slice(-shown.length)).toEqual(shown);
    // Live output after paging still gets fresh keys.
    const live = applyToSession(app, "s", user("later"), T).open["s"]!.items.map((i) => i.key);
    expect(new Set(live).size).toBe(live.length);
  });

  test("a message split across the seam stays one item, under the key it was shown with", () => {
    const before = showing([chunk("second half"), user("next")]);
    const key = before.open["s"]!.items[0]!.key;
    const app = prependHistory(before, "s", [user("q"), thought("why "), chunk("first half, ")], { hasMore: false, cursor: null }, T);
    const items = app.open["s"]!.items;
    expect(items.map((i) => i.kind)).toEqual(["user", "assistant", "user"]);
    expect(items[1]).toMatchObject({ key, text: "first half, second half", thought: "why " });
  });

  test("the position moves to the page's own, and the request is no longer in flight", () => {
    const loading = setHistoryLoading(showing([chunk("x")]), "s", true);
    expect(loading.open["s"]!.history).toMatchObject({ loading: true, hasMore: true, cursor: CURSOR });
    const app = prependHistory(loading, "s", [user("old")], { hasMore: true, cursor: OLDER }, T);
    expect(app.open["s"]!.history).toMatchObject({ loading: false, hasMore: true, cursor: OLDER });
    const done = prependHistory(app, "s", [user("oldest")], { hasMore: false, cursor: null }, T);
    expect(done.open["s"]!.history).toMatchObject({ hasMore: false, cursor: null });
  });

  test("a call already on screen is not listed twice, and keeps the outcome it was shown with", () => {
    const before = showing([call("c1"), done("c1", { rawOutput: "final" })]);
    const app = prependHistory(before, "s", [user("go"), call("c1")], { hasMore: false, cursor: null }, T);
    const s = app.open["s"]!;
    expect(s.items.map((i) => i.kind)).toEqual(["user", "tool"]);
    expect(s.tools["c1"]).toMatchObject({ status: "completed", output: "final", input: { path: "/p" } });
  });

  test("a call whose start is on the older page moves there, taking its row and what was learnt since", () => {
    // Only the result had been seen, so the call was listed where the result came, under defaults.
    const before = showing([chunk("working "), done("c1", { rawOutput: "final" }), chunk("on it")]);
    const row = before.open["s"]!.items.find((i) => i.kind === "tool")!.key;
    expect(before.open["s"]!.tools["c1"]).toMatchObject({ title: "c1", toolKind: "other" });

    const app = prependHistory(before, "s", [user("go"), call("c1")], { hasMore: false, cursor: null }, T);
    const s = app.open["s"]!;
    // The text the row had split is one message again, as a replay from the start shows it.
    expect(s.items.map((i) => (i.kind === "tool" ? `tool:${i.id}` : `${i.kind}:${i.text}`)))
      .toEqual(["user:go", "tool:c1", "assistant:working on it"]);
    expect(s.items[1]!.key).toBe(row);
    expect(s.tools["c1"]).toMatchObject({ title: "file_edit", toolKind: "edit", status: "completed", output: "final", input: { path: "/p" } });
    expect(shape(s)).toEqual(shape(showing([user("go"), call("c1"), chunk("working "), done("c1", { rawOutput: "final" }), chunk("on it")], null).open["s"]!));
  });

  test("two messages the user sent one after the other are not run together by paging", () => {
    let app = showing([chunk("reply")]);
    app = addLocalUserMessage(app, "s", "one");
    app = addLocalUserMessage(app, "s", "two");
    app = prependHistory(app, "s", [user("old")], { hasMore: false, cursor: null }, T);
    expect(app.open["s"]!.items.map((i) => (i.kind === "tool" ? i.id : i.text))).toEqual(["old", "reply", "one", "two"]);
  });

  test("a failed request is remembered until the next one starts", () => {
    const failed = setHistoryLoading(showing([chunk("x")]), "s", false, true);
    expect(failed.open["s"]!.history).toMatchObject({ loading: false, failed: true });
    const retried = setHistoryLoading(failed, "s", true);
    expect(retried.open["s"]!.history!.failed).toBeUndefined();
  });

  test("a session loaded whole has no position, and ignores pages and loading marks", () => {
    const whole = showing([chunk("x")], null);
    expect(whole.open["s"]!.history).toBeUndefined();
    expect(prependHistory(whole, "s", [user("stray")], { hasMore: false, cursor: null }, T)).toBe(whole);
    expect(setHistoryLoading(whole, "s", true)).toBe(whole);
    expect(setHistory(whole, "s", null)).toBe(whole);
    expect(setHistory(emptyApp, "missing", { hasMore: true, cursor: CURSOR })).toBe(emptyApp);
    expect(prependHistory(emptyApp, "missing", [], { hasMore: false, cursor: null }, T)).toBe(emptyApp);
  });

  test("loading a session again starts from a clean transcript and a clean position", () => {
    const paged = prependHistory(showing([chunk("x")]), "s", [user("old")], { hasMore: true, cursor: OLDER }, T);
    const again = beginReplay(paged, "s");
    expect(again.open["s"]!.items).toHaveLength(0);
    expect(again.open["s"]!.history).toBeUndefined();
  });

  test("paging never mutates the state it was given", () => {
    const before = showing([chunk("x"), call("c1")]);
    const frozen = JSON.stringify(before);
    prependHistory(before, "s", [user("old"), call("c0")], { hasMore: false, cursor: null }, T);
    setHistoryLoading(before, "s", true);
    expect(JSON.stringify(before)).toBe(frozen);
  });
});

describe("going on after a lost connection", () => {
  const at = (index: number) => ({ index, ts: "2026-01-01T00:00:00Z", digest: `d${index}` });
  const user = (text: string): SessionUpdate => ({ kind: "user_chunk", text });
  const show = (app: AppState, updates: SessionUpdate[]) => updates.reduce((a, u) => applyToSession(a, "s", u, T), app);
  const shape = (s: SessionState) => ({
    // Times differ by how a message was seen (arrival or record), not by what it says.
    items: s.items.map((item) => Object.fromEntries(Object.entries(item).filter(([k]) => k !== "key" && k !== "at"))),
    tools: Object.fromEntries(Object.entries(s.tools).map(([id, { startedAt: _at, ...rest }]) => [id, rest])),
  });
  const state = (app: AppState) => app.open["s"]!;
  const drop = (app: AppState): AppState => ({ ...app, open: { ...app.open, s: lostTrack(state(app)) } });

  const BEFORE = [user("q1"), chunk("a1"), call("c0"), done("c0", { rawOutput: "r0" }), chunk("tail")];
  // One turn as it is recorded, message by message, and as it is streamed.
  const TURN: SessionUpdate[][] = [
    [{ kind: "thought_chunk", text: "hmm" }, chunk("let me look"), call("c1")], [done("c1", { rawOutput: "r1" })],
    [call("c2")], [done("c2", { rawOutput: "r2" })], [chunk("all done, bye")],
  ];
  const STREAMED: SessionUpdate[] = [
    { kind: "thought_chunk", text: "hm" }, { kind: "thought_chunk", text: "m" }, chunk("let me "), chunk("look"), call("c1"), done("c1", { rawOutput: "r1" }),
    call("c2"), done("c2", { rawOutput: "r2" }), chunk("all done"), chunk(", bye"),
  ];
  const opened = () => catchUp(beginReplay(emptyApp, "s"), "s", { resumed: false, updates: BEFORE, end: at(5) }, T);
  const prompted = () => reachCheckpoint(show(opened(), [user("q2")]), "s", { turn: "started", cursor: at(6) }).app;

  test("cut off anywhere in a turn, what was missed completes it, and nothing already right is redrawn", () => {
    const whole = state(show(prompted(), STREAMED));
    for (let cut = 0; cut <= STREAMED.length; cut++) {
      const app = drop(show(prompted(), STREAMED.slice(0, cut)));
      const before = state(app).items;
      const after = state(catchUp(app, "s", { resumed: true, updates: TURN.flat(), end: at(11) }, T));
      expect(shape(after)).toEqual(shape(whole));
      expect(after.replaying).toBe(false);
      // Every row on screen keeps its key; all but the one being written keep their object too.
      expect(after.items.slice(0, before.length).map((i) => i.key)).toEqual(before.map((i) => i.key));
      before.slice(0, -1).forEach((item, i) => expect(after.items[i]).toBe(item));
      expect(new Set(after.items.map((i) => i.key)).size).toBe(after.items.length);
    }
  });

  test("a reply still being written is kept, though the server has not recorded it yet", () => {
    const app = drop(show(prompted(), [...STREAMED.slice(0, 6), chunk("so far")]));
    const after = state(catchUp(app, "s", { resumed: true, updates: TURN.slice(0, 2).flat(), end: at(8) }, T));
    expect(after.items.at(-1)).toMatchObject({ kind: "assistant", text: "so far" });
    expect(shape(after)).toEqual(shape(state(app)));
    // It is not counted as complete: going on again starts before it.
    expect(after.synced).toMatchObject({ cursor: at(8), following: false });
    expect(after.synced!.items).toHaveLength(after.items.length - 1);
  });

  test("text with a hole in it is replaced by the recorded text, not kept or doubled", () => {
    const app = drop(show(prompted(), [chunk("one ")]));
    const live = show(app, [chunk("three")]); // "two " was sent while we were away
    const after = state(catchUp(live, "s", { resumed: true, updates: [chunk("one two three")], end: at(7) }, T));
    expect(after.items.at(-1)).toMatchObject({ text: "one two three" });
    expect(after.items).toHaveLength(state(live).items.length);
  });

  test("a call that finished while the messages were on their way stays finished", () => {
    const app = show(drop(show(prompted(), [call("c1")])), [done("c1", { rawOutput: "r1" })]);
    const after = state(catchUp(app, "s", { resumed: true, updates: [call("c1")], end: at(7) }, T));
    expect(after.tools["c1"]).toMatchObject({ status: "completed", output: "r1" });
  });

  test("nothing missed changes nothing on screen", () => {
    const app = drop(opened());
    const after = state(catchUp(app, "s", { resumed: true, updates: [], end: at(5) }, T));
    after.items.forEach((item, i) => expect(item).toBe(state(app).items[i]!));
    expect(after.items).toHaveLength(state(app).items.length);
  });

  test("messages that are not a continuation stand alone", () => {
    const app = drop(show(prompted(), [chunk("partial")]));
    const after = state(catchUp(app, "s", { resumed: false, updates: [user("summary"), chunk("newest")], end: at(3) }, T));
    expect(shape(after)).toEqual(shape(fold([user("summary"), chunk("newest")])));
  });

  test("older messages loaded in between are part of what stays", () => {
    const paged = prependHistory(setHistory(prompted(), "s", { hasMore: true, cursor: at(1) }), "s", [user("q0"), chunk("a0")], { hasMore: false, cursor: null }, T);
    const after = state(catchUp(drop(paged), "s", { resumed: true, updates: TURN.flat(), end: at(11) }, T));
    expect(after.items.slice(0, 2)).toMatchObject([{ text: "q0" }, { text: "a0" }]);
    expect(shape(after)).toEqual(shape(state(show(paged, STREAMED))));
  });

  test("a turn seen from start to end is known to be complete", () => {
    const { app, missed } = reachCheckpoint(show(prompted(), STREAMED), "s", { turn: "ended", cursor: at(11) });
    expect(missed).toBe(false);
    expect(state(app).synced).toMatchObject({ cursor: at(11), following: false });
    expect(state(app).synced!.items).toBe(state(app).items);
  });

  test("the end of a turn not seen from its start is a sign that something was missed", () => {
    const end = { turn: "ended", cursor: at(11) } as const;
    // Another client's prompt; a connection lost halfway; messages in between that nobody sent us.
    expect(reachCheckpoint(show(opened(), STREAMED), "s", end)).toMatchObject({ missed: true });
    expect(reachCheckpoint(show(drop(prompted()), STREAMED), "s", end)).toMatchObject({ missed: true });
    const later = reachCheckpoint(show(opened(), [user("q2")]), "s", { turn: "started", cursor: at(9) });
    expect(later.missed).toBe(false);
    expect(state(later.app).synced!.cursor).toEqual(at(5));
    expect(reachCheckpoint(later.app, "s", end).missed).toBe(true);
    expect(reachCheckpoint(emptyApp, "gone", end)).toEqual({ app: emptyApp, missed: false });
  });
});

describe("message times", () => {
  const open = (replaying: boolean): SessionState => ({ ...newSession("s"), replaying });
  const times = (s: SessionState) => s.items.map((i) => (i.kind === "tool" ? undefined : i.at));

  test("a live message is dated by its arrival and keeps that time while it grows", () => {
    let s = applyUpdate(open(false), { kind: "agent_chunk", text: "a" }, 1000);
    s = applyUpdate(s, { kind: "agent_chunk", text: "b" }, 2000);
    expect(times(s)).toEqual([1000]);
  });

  test("a replayed message takes the recorded time, or none", () => {
    let s = applyUpdate(open(true), { kind: "user_chunk", text: "q", at: 5 }, 9000);
    s = applyUpdate(s, { kind: "agent_chunk", text: "a" }, 9000);
    expect(times(s)).toEqual([5, undefined]);
  });
});
