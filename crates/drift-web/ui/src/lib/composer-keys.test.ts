import { describe, expect, test } from "bun:test";
import { COMPOSITION_END_GRACE_MS, keyAction, matchCommands, slashQuery, type KeyInfo } from "./composer-keys";

const key = (over: Partial<KeyInfo> = {}): KeyInfo => ({
  key: "Enter", shiftKey: false, ctrlKey: false, metaKey: false, altKey: false, isComposing: false, keyCode: 13, ...over,
});

describe("Enter", () => {
  test("sends", () => expect(keyAction(key(), null)).toBe("send"));
  test("with Shift inserts a newline", () => expect(keyAction(key({ shiftKey: true }), null)).toBe("newline"));

  test("while an input method is composing, Enter confirms the candidate and never sends", () => {
    expect(keyAction(key({ isComposing: true }), null)).toBe("default");
  });

  test("keyCode 229 (what Chrome and Firefox report for an IME-consumed key) never sends", () => {
    expect(keyAction(key({ keyCode: 229 }), null)).toBe("default");
    expect(keyAction(key({ keyCode: 229, isComposing: false }), null)).toBe("default");
  });

  test("Safari: an Enter right after compositionend is the confirming keystroke, not a send", () => {
    expect(keyAction(key(), 0)).toBe("default");
    expect(keyAction(key(), COMPOSITION_END_GRACE_MS - 1)).toBe("default");
  });

  test("an Enter well after composition ended sends", () => {
    expect(keyAction(key(), COMPOSITION_END_GRACE_MS)).toBe("send");
    expect(keyAction(key(), 5000)).toBe("send");
  });

  test("composition that never happened (null) does not block a send", () => {
    expect(keyAction(key(), null)).toBe("send");
  });

  test("a clock that went backwards does not block a send forever", () => {
    expect(keyAction(key(), -5)).toBe("send");
  });

  test("Shift+Enter during composition is still left to the IME", () => {
    expect(keyAction(key({ shiftKey: true, isComposing: true }), null)).toBe("default");
  });

  test("Ctrl/Cmd/Alt+Enter are left to the browser", () => {
    for (const mod of ["ctrlKey", "metaKey", "altKey"] as const) expect(keyAction(key({ [mod]: true }), null)).toBe("default");
  });

  test("other keys are untouched", () => {
    for (const k of ["a", "Tab", "Escape", "ArrowUp", " ", "NumpadEnter"]) expect(keyAction(key({ key: k }), null)).toBe("default");
  });
});

describe("slash commands", () => {
  test("a command is being typed only at the very start, before any space", () => {
    expect(slashQuery("/")).toBe("");
    expect(slashQuery("/com")).toBe("com");
    expect(slashQuery("/compact")).toBe("compact");
  });
  test("is not triggered mid-message, after a space, or by a path", () => {
    for (const t of ["", "hello", "hello /x", "/compact now", " /x", "/a/b", "//"]) expect(slashQuery(t)).toBeNull();
  });
  test("matches prefixes first, then substrings, case-insensitively", () => {
    const cmds = [{ name: "recent" }, { name: "compact" }, { name: "mark" }, { name: "metadata" }];
    expect(matchCommands(cmds, "").map((c) => c.name)).toEqual(["recent", "compact", "mark", "metadata"]);
    expect(matchCommands(cmds, "m").map((c) => c.name)).toEqual(["mark", "metadata", "compact"]);
    expect(matchCommands(cmds, "COMP").map((c) => c.name)).toEqual(["compact"]);
    expect(matchCommands(cmds, "zzz")).toEqual([]);
  });
});
