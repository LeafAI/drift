import { describe, expect, test } from "bun:test";
import { NEAR_TOP_PX, anchoredScrollTop, cannotScroll, shouldLoadOlder } from "./history-scroll";

describe("when to fetch older history", () => {
  const at = (scrollTop: number, scrollHeight = 5000, clientHeight = 800) => ({ scrollTop, scrollHeight, clientHeight });

  test("near the top, but not in the middle or at the bottom", () => {
    expect(shouldLoadOlder(at(0))).toBe(true);
    expect(shouldLoadOlder(at(NEAR_TOP_PX))).toBe(true);
    expect(shouldLoadOlder(at(NEAR_TOP_PX + 1))).toBe(false);
    expect(shouldLoadOlder(at(4200))).toBe(false);
  });

  test("a transcript too short to scroll asks at once, or the reader never could", () => {
    expect(shouldLoadOlder(at(0, 600, 800))).toBe(true);
    expect(shouldLoadOlder(at(0, 800, 800))).toBe(true);
  });

  test("a pane that is not displayed asks for nothing, however it measures", () => {
    // `display: none` reports zero for everything, which looks both "at the top" and "too short".
    const hidden = at(0, 0, 0);
    expect(shouldLoadOlder(hidden)).toBe(false);
    expect(cannotScroll(hidden)).toBe(false);
    expect(cannotScroll(at(0, 600, 800))).toBe(true);
    expect(cannotScroll(at(0, 5000, 800))).toBe(false);
  });

  test("the threshold can be set", () => {
    expect(shouldLoadOlder(at(350), 400)).toBe(true);
    expect(shouldLoadOlder(at(350), 100)).toBe(false);
  });
});

describe("keeping the reader's place", () => {
  test("content added above pushes the position down by exactly its height", () => {
    expect(anchoredScrollTop(120, 5000, 6500)).toBe(1620);
    expect(anchoredScrollTop(0, 800, 2400)).toBe(1600);
  });

  test("nothing added leaves the position alone", () => {
    expect(anchoredScrollTop(120, 5000, 5000)).toBe(120);
  });

  test("a transcript that got shorter never scrolls the reader upwards", () => {
    expect(anchoredScrollTop(120, 5000, 4000)).toBe(120);
  });
});
