import { describe, expect, test } from "bun:test";
import { isWaiting, secondsLeft, startCountdown } from "./countdown";

describe("countdown", () => {
  test("counts down in whole seconds, rounding up", () => {
    const c = startCountdown(1000, 29);
    expect(secondsLeft(c, 1000)).toBe(29);
    expect(secondsLeft(c, 1001)).toBe(29);
    expect(secondsLeft(c, 2000)).toBe(28);
    expect(secondsLeft(c, 29_999)).toBe(1);
    expect(secondsLeft(c, 30_000)).toBe(0);
  });
  test("never goes negative and ends cleanly", () => {
    const c = startCountdown(0, 5);
    expect(secondsLeft(c, 99_999)).toBe(0);
    expect(isWaiting(c, 4_999)).toBe(true);
    expect(isWaiting(c, 5_000)).toBe(false);
  });
  test("is derived from a deadline, so time passing while the tab slept is accounted for", () => {
    const c = startCountdown(0, 30);
    // No ticks at all for 25 seconds (a background tab), then one look.
    expect(secondsLeft(c, 25_000)).toBe(5);
  });
  test("no countdown means no wait", () => {
    expect(secondsLeft(null, 0)).toBe(0);
    expect(isWaiting(null, 0)).toBe(false);
  });
  test("a negative or zero wait is already over", () => {
    expect(isWaiting(startCountdown(0, 0), 0)).toBe(false);
    expect(isWaiting(startCountdown(0, -5), 0)).toBe(false);
  });
});
