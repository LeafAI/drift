import { describe, expect, test } from "bun:test";
import { splitMessageBlocks, wrapLine } from "./copy";

describe("splitMessageBlocks", () => {
  test("keeps plain text as a single block", () => {
    expect(splitMessageBlocks("Hello world")).toEqual([{ kind: "text", text: "Hello world" }]);
  });

  test("splits fenced code blocks cleanly", () => {
    const src = "Before\n\n```ts\nconst x = 1;\n```\n\nAfter";
    expect(splitMessageBlocks(src)).toEqual([
      { kind: "text", text: "Before" },
      { kind: "code", lang: "ts", text: "const x = 1;" },
      { kind: "text", text: "After" },
    ]);
  });

  test("returns empty for whitespace-only input", () => {
    expect(splitMessageBlocks("   \n  ")).toEqual([]);
  });
});

describe("wrapLine", () => {
  const measure = (s: string) => s.length;

  test("wraps on whitespace boundaries", () => {
    expect(wrapLine("one two three four", 9, measure)).toEqual(["one two", "three", "four"]);
  });

  test("hard-breaks long unbroken tokens", () => {
    expect(wrapLine("abcdefghij", 4, measure)).toEqual(["abcd", "efgh", "ij"]);
  });

  test("preserves empty lines", () => {
    expect(wrapLine("", 10, measure)).toEqual([""]);
  });
});
