import { describe, expect, test } from "bun:test";
import { computeNextRunPreview, validateScheduleInput } from "./SchedulerPanel";

describe("SchedulerPanel validation & preview", () => {
  test("rejects invalid timezone and short intervals", () => {
    expect(validateScheduleInput({ name: "job", kind: "interval", expression: "10", timezone: "UTC" })).toContain("60");
    expect(validateScheduleInput({ name: "job", kind: "interval", expression: "300", timezone: "Mars/Phobos" })).toContain("timezone");
    expect(validateScheduleInput({ name: "", kind: "interval", expression: "300", timezone: "UTC" })).toContain("name");
  });

  test("validates cron expressions and computes interval preview", () => {
    expect(validateScheduleInput({ name: "cron", kind: "cron", expression: "0 * * * *", timezone: "UTC" })).toBeNull();
    expect(validateScheduleInput({ name: "bad", kind: "cron", expression: "* *", timezone: "UTC" })).toContain("5 or 6");
    const now = 1_700_000_000_000;
    expect(computeNextRunPreview("interval", "300", "UTC", now)).toBe(new Date(now + 300_000).toISOString());
  });
});
