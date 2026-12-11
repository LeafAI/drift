import { describe, expect, test } from "bun:test";
import {
  COMPOSITION_END_GRACE_MS,
  keyAction,
  matchCommands,
  slashQuery,
  stepHistory,
  type KeyInfo,
} from "./composer-keys";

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

describe("history navigation", () => {
  const history = ["first prompt", "second prompt", "multi\nline prompt"];

  test("ArrowUp walks backwards and saves the unsent draft, ArrowDown restores it", () => {
    const s1 = stepHistory({
      key: "ArrowUp",
      text: "wip draft",
      selectionStart: 9,
      selectionEnd: 9,
      history,
      index: null,
      savedDraft: "",
    });
    expect(s1).toEqual({ text: "multi\nline prompt", index: 2, savedDraft: "wip draft" });

    // On a multi-line recalled message, ArrowUp on the second line moves inside the textarea first.
    const inner = stepHistory({
      key: "ArrowUp",
      text: s1!.text,
      selectionStart: s1!.text.length,
      selectionEnd: s1!.text.length,
      history,
      index: s1!.index,
      savedDraft: s1!.savedDraft,
    });
    expect(inner).toBeNull();

    // Once on the first line, ArrowUp steps to the older message.
    const s2 = stepHistory({
      key: "ArrowUp",
      text: s1!.text,
      selectionStart: 2,
      selectionEnd: 2,
      history,
      index: s1!.index,
      savedDraft: s1!.savedDraft,
    });
    expect(s2).toEqual({ text: "second prompt", index: 1, savedDraft: "wip draft" });

    // Clamps at the oldest message.
    const s3 = stepHistory({
      key: "ArrowUp",
      text: s2!.text,
      selectionStart: 0,
      selectionEnd: 0,
      history,
      index: s2!.index,
      savedDraft: s2!.savedDraft,
    });
    expect(s3).toEqual({ text: "first prompt", index: 0, savedDraft: "wip draft" });
    const s4 = stepHistory({
      key: "ArrowUp",
      text: s3!.text,
      selectionStart: 0,
      selectionEnd: 0,
      history,
      index: s3!.index,
      savedDraft: s3!.savedDraft,
    });
    expect(s4).toEqual({ text: "first prompt", index: 0, savedDraft: "wip draft" });

    // ArrowDown walks forward and finally restores the saved draft.
    const d1 = stepHistory({
      key: "ArrowDown",
      text: "second prompt",
      selectionStart: 13,
      selectionEnd: 13,
      history,
      index: 1,
      savedDraft: "wip draft",
    });
    expect(d1).toEqual({ text: "multi\nline prompt", index: 2, savedDraft: "wip draft" });

    const d2 = stepHistory({
      key: "ArrowDown",
      text: d1!.text,
      selectionStart: d1!.text.length,
      selectionEnd: d1!.text.length,
      history,
      index: d1!.index,
      savedDraft: d1!.savedDraft,
    });
    expect(d2).toEqual({ text: "wip draft", index: null, savedDraft: "" });
  });

  test("ignores ArrowDown when not browsing history, empty history, or active text selection", () => {
    expect(stepHistory({
      key: "ArrowDown",
      text: "hello",
      selectionStart: 5,
      selectionEnd: 5,
      history,
      index: null,
      savedDraft: "",
    })).toBeNull();
    expect(stepHistory({
      key: "ArrowUp",
      text: "",
      selectionStart: 0,
      selectionEnd: 0,
      history: [],
      index: null,
      savedDraft: "",
    })).toBeNull();
    expect(stepHistory({
      key: "ArrowUp",
      text: "hello",
      selectionStart: 0,
      selectionEnd: 3,
      history,
      index: null,
      savedDraft: "",
    })).toBeNull();
  });
});
