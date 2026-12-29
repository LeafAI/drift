import { describe, expect, test } from "bun:test";
import { captureScale, flattenRules } from "./snapshot";

const rule = (cssText: string) => ({ cssText }) as CSSRule;
const media = (mediaText: string, ...inner: CSSRule[]) =>
  ({ cssText: "@media", media: { mediaText }, cssRules: inner }) as unknown as CSSRule;

describe("captureScale", () => {
  test("keeps the wanted scale for an ordinary message", () => {
    expect(captureScale(760, 1000, 2)).toBe(2);
  });

  test("shrinks a very long one to what a canvas can hold", () => {
    const scale = captureScale(760, 40_000, 2);
    expect(scale * 40_000).toBeLessThanOrEqual(16_384);
  });
});

describe("flattenRules", () => {
  test("keeps the rules of queries that match now and drops the others", () => {
    const css = flattenRules(
      [rule("a {}"), media("dark", rule("b {}"), media("wide", rule("c {}"))), media("narrow", rule("d {}"))],
      (query) => query !== "narrow",
    );
    expect(css.split("\n").filter(Boolean)).toEqual(["a {}", "b {}", "c {}"]);
  });
});
