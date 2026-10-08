import { describe, expect, test } from "bun:test";
import { formatBytes, unavailableMessage } from "./format";

describe("formatBytes", () => {
  test("scales", () => {
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(1023)).toBe("1023 B");
    expect(formatBytes(1536)).toBe("1.5 KB");
    expect(formatBytes(300 * 1024)).toBe("300 KB");
    expect(formatBytes(5 * 1024 * 1024)).toBe("5.0 MB");
  });
});

describe("unavailableMessage", () => {
  test("says why, with the sizes", () => {
    expect(unavailableMessage("too_many_lines", 30000, 31000)).toContain("30000");
    expect(unavailableMessage("too_different", 6000, 6100)).toContain("rewrite");
    expect(unavailableMessage("too_many_rows", 0, 9000)).toContain("9000");
  });
});
