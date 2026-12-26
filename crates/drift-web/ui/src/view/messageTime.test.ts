import { describe, expect, test } from "bun:test";
import { messageTime } from "./messageTime";

const now = new Date(2026, 11, 27, 15, 0).getTime();
const clock = (at: Date) => at.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });

describe("messageTime", () => {
  test("shows only the clock for today", () => {
    const at = new Date(2026, 11, 27, 9, 5);
    expect(messageTime(at.getTime(), now)).toBe(clock(at));
  });

  test("adds the date for an earlier day, and the year for an earlier year", () => {
    const yesterday = new Date(2026, 11, 26, 23, 59);
    const older = new Date(2025, 0, 2, 8, 0);
    expect(messageTime(yesterday.getTime(), now)).toContain(clock(yesterday));
    expect(messageTime(yesterday.getTime(), now)).not.toBe(clock(yesterday));
    expect(messageTime(yesterday.getTime(), now)).not.toContain("2026");
    expect(messageTime(older.getTime(), now)).toContain("2025");
  });
});
