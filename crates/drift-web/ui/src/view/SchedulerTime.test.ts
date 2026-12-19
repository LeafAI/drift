import { describe, expect, test } from "bun:test";
import { formatSchedulerRemaining, formatSchedulerInterval } from "./DiffPanel";

describe("scheduler time labels", () => {
  const now = Date.parse("2026-12-19T12:00:00Z");
  test("formats upcoming timers and due timers", () => {
    expect(formatSchedulerRemaining("2026-12-19T12:00:25Z", now)).toBe("in 25s");
    expect(formatSchedulerRemaining("2026-12-19T12:05:00Z", now)).toBe("in 5m");
    expect(formatSchedulerRemaining("2026-12-19T14:00:00Z", now)).toBe("in 2h");
    expect(formatSchedulerRemaining("2026-12-20T12:00:00Z", now)).toBe("in 1d");
    expect(formatSchedulerRemaining("2026-12-19T11:50:00Z", now)).toBe("due now");
    expect(formatSchedulerRemaining("invalid", now)).toBe("time unavailable");
  });
  test("formats recurring intervals", () => {
    expect(formatSchedulerInterval(60)).toBe("1m");
    expect(formatSchedulerInterval(900)).toBe("15m");
    expect(formatSchedulerInterval(3600)).toBe("1h");
    expect(formatSchedulerInterval(86400)).toBe("1d");
  });
});
