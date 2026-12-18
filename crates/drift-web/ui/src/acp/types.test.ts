import { describe, expect, test } from "bun:test";
import {
  decodeRawOutput,
  parseDiffTruncation,
  parseModes,
  parseSessionList,
  parseSessionUpdate,
  parseToolContent,
} from "./types";

const upd = (update: unknown, extra: Record<string, unknown> = {}) =>
  parseSessionUpdate({ sessionId: "s1", update, ...extra });

describe("session list", () => {
  test("parses real drift list items and ignores unknown fields", () => {
    const list = parseSessionList({
      sessions: [
        { sessionId: "1", cwd: "/p", title: "Fix bug", updatedAt: "2026-10-08T04:43:54+00:00", _meta: { messageCount: 3 } },
      ],
    });
    expect(list).toEqual([{ id: "1", title: "Fix bug", cwd: "/p", updatedAt: "2026-10-08T04:43:54+00:00" }]);
  });

  test("a missing or blank title becomes 'Untitled'", () => {
    const list = parseSessionList({ sessions: [{ sessionId: "1" }, { sessionId: "2", title: "   " }] });
    expect(list.map((s) => s.title)).toEqual(["Untitled", "Untitled"]);
  });

  test("garbage yields an empty list, never an exception", () => {
    for (const bad of [null, 5, "x", {}, { sessions: "no" }, { sessions: [null, 3, {}] }]) {
      expect(parseSessionList(bad)).toEqual([]);
    }
  });

  test("parses _meta.active when present as a boolean", () => {
    const list = parseSessionList({
      sessions: [
        { sessionId: "a", title: "Open", cwd: "/p", updatedAt: "2026-10-08T00:00:00Z", _meta: { active: true } },
        { sessionId: "b", title: "Closed", cwd: "/p", updatedAt: "2026-10-08T00:00:00Z", _meta: { active: false } },
        { sessionId: "c", title: "Bad", cwd: "/p", updatedAt: "2026-10-08T00:00:00Z", _meta: { active: "yes" } },
      ],
    });
    expect(list.map((s) => s.active)).toEqual([true, false, undefined]);
    expect("active" in list[2]!).toBe(false);
  });
});

describe("modes", () => {
  test("parses the current mode and the available ones", () => {
    const m = parseModes({ currentModeId: "ask", availableModes: [{ id: "ask", name: "Ask", description: "d" }, { id: "plan" }, null] });
    expect(m).toEqual({
      current: "ask",
      available: [
        { id: "ask", name: "Ask", description: "d" },
        { id: "plan", name: "plan", description: "" },
      ],
    });
  });

  test("malformed mode state is null", () => {
    expect(parseModes(null)).toBeNull();
    expect(parseModes({ availableModes: [] })).toBeNull();
    expect(parseModes({ currentModeId: "x" })).toBeNull();
  });
});

describe("message chunks", () => {
  test("agent, user and thought text", () => {
    const text = { type: "text", text: "hi" };
    expect(upd({ sessionUpdate: "agent_message_chunk", content: text })?.update).toEqual({ kind: "agent_chunk", text: "hi" });
    expect(upd({ sessionUpdate: "user_message_chunk", content: text })?.update).toEqual({ kind: "user_chunk", text: "hi" });
    expect(upd({ sessionUpdate: "agent_thought_chunk", content: text })?.update).toEqual({ kind: "thought_chunk", text: "hi" });
  });

  test("a non-text content block contributes no text but is not an error", () => {
    const r = upd({ sessionUpdate: "agent_message_chunk", content: { type: "image", data: "x" } });
    expect(r?.update).toEqual({ kind: "agent_chunk", text: "" });
  });
});

describe("tool calls", () => {
  test("a tool_call parses with sensible defaults", () => {
    const r = upd({ sessionUpdate: "tool_call", toolCallId: "c1", title: "file_edit", kind: "edit", rawInput: { path: "/p" } });
    expect(r?.update).toEqual({
      kind: "tool_call", id: "c1", title: "file_edit", toolKind: "edit", status: "in_progress", rawInput: { path: "/p" },
    });
    expect(upd({ sessionUpdate: "tool_call", toolCallId: "c2" })?.update).toMatchObject({ title: "c2", toolKind: "other" });
  });

  test("a tool_call with no id is skipped", () => {
    expect(upd({ sessionUpdate: "tool_call", title: "x" })).toBeNull();
    expect(upd({ sessionUpdate: "tool_call_update", status: "completed" })).toBeNull();
  });

  test("the completed update from a file edit carries its diff first, then text, exactly as drift sends it", () => {
    const r = upd({
      sessionUpdate: "tool_call_update", toolCallId: "c1", status: "completed", title: "file_write",
      content: [
        { type: "diff", path: "/p/f", oldText: "a\n", newText: "b\n" },
        { type: "content", content: { type: "text", text: "{\"bytes_written\":2}" } },
      ],
      rawOutput: "{\"bytes_written\":2}",
      _meta: { toolName: "file_write" },
    });
    expect(r?.update).toEqual({
      kind: "tool_call_update", id: "c1", title: "file_write", status: "completed",
      content: [
        { type: "diff", path: "/p/f", oldText: "a\n", newText: "b\n" },
        { type: "text", text: "{\"bytes_written\":2}" },
      ],
      rawOutput: "{\"bytes_written\":2}",
    });
  });

  test("a call a script made names the script call it belongs to, from _meta.parentToolCallId", () => {
    const started = upd({ sessionUpdate: "tool_call", toolCallId: "s.1", title: "file_write", kind: "edit", status: "in_progress", _meta: { toolName: "file_write", parentToolCallId: "s" } });
    expect(started?.update).toMatchObject({ kind: "tool_call", id: "s.1", parentId: "s" });
    const finished = upd({ sessionUpdate: "tool_call_update", toolCallId: "s.1", status: "completed", _meta: { parentToolCallId: "s" } });
    expect(finished?.update).toMatchObject({ kind: "tool_call_update", id: "s.1", parentId: "s" });
  });

  test("a call the model made itself has no parentId key at all", () => {
    const r = upd({ sessionUpdate: "tool_call", toolCallId: "c", title: "x", _meta: { toolName: "x" } });
    expect("parentId" in (r!.update as object)).toBe(false);
    const u = upd({ sessionUpdate: "tool_call_update", toolCallId: "c", status: "completed" });
    expect("parentId" in (u!.update as object)).toBe(false);
  });

  test("a parentToolCallId that is not a non-empty string is ignored", () => {
    for (const bad of [3, null, "", {}, ["s"]]) {
      const r = upd({ sessionUpdate: "tool_call", toolCallId: "c", title: "x", _meta: { parentToolCallId: bad } });
      expect("parentId" in (r!.update as object)).toBe(false);
    }
  });

  test("a created file has a diff with no oldText key at all", () => {
    const c = parseToolContent([{ type: "diff", path: "/p", newText: "x" }]);
    expect(c).toEqual([{ type: "diff", path: "/p", newText: "x" }]);
    expect("oldText" in c[0]!).toBe(false);
  });

  test("malformed content blocks are dropped one by one", () => {
    expect(parseToolContent([null, 3, { type: "diff" }, { type: "diff", path: "/p" }, { type: "content", content: { type: "image" } }, { type: "weird" }])).toEqual([]);
    expect(parseToolContent("nope")).toEqual([]);
  });

  test("an update with no content field does not claim to have emptied the content", () => {
    const r = upd({ sessionUpdate: "tool_call_update", toolCallId: "c", status: "in_progress" });
    expect(r?.update).toEqual({ kind: "tool_call_update", id: "c", status: "in_progress" });
    expect("content" in (r!.update as object)).toBe(false);
  });

  test("the too-large note is read from _meta.diff", () => {
    const t = parseDiffTruncation({ diff: { path: "/p/big", truncated: true, oldBytes: null, newBytes: 300000 } });
    expect(t).toEqual({ path: "/p/big", oldBytes: null, newBytes: 300000 });
    expect(parseDiffTruncation({ diff: { truncated: false } })).toBeUndefined();
    expect(parseDiffTruncation({})).toBeUndefined();
    const r = upd({ sessionUpdate: "tool_call_update", toolCallId: "c", status: "completed", _meta: { diff: { path: "/p", truncated: true, newBytes: 9 } } });
    expect((r!.update as any).truncation).toEqual({ path: "/p", oldBytes: null, newBytes: 9 });
  });

  test("rawOutput that drift sent as a JSON string is decoded; plain text is kept", () => {
    expect(decodeRawOutput("{\"a\":1}")).toEqual({ a: 1 });
    expect(decodeRawOutput("Error: boom")).toBe("Error: boom");
    expect(decodeRawOutput({ already: "object" })).toEqual({ already: "object" });
    expect(decodeRawOutput(undefined)).toBeUndefined();
  });
});

describe("other updates", () => {
  test("commands carry their hint", () => {
    const r = upd({ sessionUpdate: "available_commands_update", availableCommands: [
      { name: "compact", description: "Summarize" }, { name: "recent", description: "List", input: { hint: "[n]" } }, { description: "no name" }] });
    expect(r?.update).toEqual({ kind: "commands", commands: [
      { name: "compact", description: "Summarize" }, { name: "recent", description: "List", hint: "[n]" }] });
  });

  test("mode, title and usage", () => {
    expect(upd({ sessionUpdate: "current_mode_update", currentModeId: "plan" })?.update).toEqual({ kind: "mode", modeId: "plan" });
    expect(upd({ sessionUpdate: "session_info_update", title: "New" })?.update).toEqual({ kind: "title", title: "New" });
    expect(upd({ sessionUpdate: "usage_update", used: 5, size: 100 })?.update).toEqual({ kind: "usage", used: 5, size: 100 });
    expect(upd({ sessionUpdate: "usage_update", used: "5" })).toBeNull();
  });

  test("an unknown update kind is skipped, not an error", () => {
    expect(upd({ sessionUpdate: "some_future_variant", x: 1 })).toBeNull();
  });

  test("garbage params are skipped", () => {
    for (const bad of [null, 1, "x", {}, { sessionId: "s" }, { update: {} }, { sessionId: 1, update: {} }]) {
      expect(parseSessionUpdate(bad)).toBeNull();
    }
  });
});

describe("permissionResolved", () => {
  const notice = (r: unknown) => parseSessionUpdate({ sessionId: "s", update: { sessionUpdate: "session_info_update" }, _meta: { permissionResolved: r } });

  test("is read from the notification's _meta", () => {
    expect(notice({ approvalId: "appr-1", outcome: "answered", optionId: "allow-once" })?.update).toEqual({
      kind: "permission_resolved", resolved: { approvalId: "appr-1", outcome: "answered", optionId: "allow-once" } });
    expect(notice({ approvalId: "appr-2", outcome: "cancelled" })?.update).toEqual({
      kind: "permission_resolved", resolved: { approvalId: "appr-2", outcome: "cancelled" } });
  });

  test("the empty session_info_update that carries it is never mistaken for a title change", () => {
    expect(notice({ approvalId: "a", outcome: "expired" })?.update.kind).toBe("permission_resolved");
  });

  test("a malformed notice falls through to the plain update, which has no title and so is skipped", () => {
    expect(notice({ outcome: "answered" })).toBeNull();
    expect(notice({ approvalId: "a", outcome: "mystery" })).toBeNull();
    expect(notice("nope")).toBeNull();
  });
});
