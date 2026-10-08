import { describe, expect, test } from "bun:test";
import { formatDuration, formatTokens, preview } from "./format";

describe("formatDuration", () => {
  test("seconds, minutes, hours", () => {
    expect(formatDuration(0)).toBe("0s");
    expect(formatDuration(59_999)).toBe("59s");
    expect(formatDuration(60_000)).toBe("1m 00s");
    expect(formatDuration(16 * 60_000 + 29_000)).toBe("16m 29s");
    expect(formatDuration(3_600_000 + 5 * 60_000)).toBe("1h 05m");
  });
  test("a negative duration (clock skew) shows as zero", () => expect(formatDuration(-5000)).toBe("0s"));
});

describe("formatTokens", () => {
  test("thousands and millions", () => {
    expect(formatTokens(0)).toBe("0");
    expect(formatTokens(999)).toBe("999");
    expect(formatTokens(1_200)).toBe("1.2K");
    expect(formatTokens(45_000)).toBe("45K");
    expect(formatTokens(1_100_000)).toBe("1.1M");
  });
});

describe("preview", () => {
  test("strings pass through, objects are pretty-printed, nothing is empty", () => {
    expect(preview("hi")).toBe("hi");
    expect(preview({ a: 1 })).toBe('{\n  "a": 1\n}');
    expect(preview(undefined)).toBe("");
    expect(preview(null)).toBe("");
  });
  test("is bounded and says how much was cut", () => {
    const out = preview("x".repeat(10_000), 100);
    expect(out.length).toBeLessThan(200);
    expect(out).toContain("9900 more characters");
  });
  test("a value that cannot be serialised does not throw", () => {
    const cyclic: any = {}; cyclic.self = cyclic;
    expect(() => preview(cyclic)).not.toThrow();
    expect(preview(10n as unknown)).toBe("10");
  });
});
