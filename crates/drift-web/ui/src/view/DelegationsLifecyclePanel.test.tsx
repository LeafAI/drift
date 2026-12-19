import { describe, expect, test } from "bun:test";
import {
  buildRetryAttempt,
  normalizeDelegationStatus,
  redactDelegationPayload,
  type DelegationRecord,
} from "./DelegationsLifecyclePanel";

describe("DelegationsLifecyclePanel state, retries, and redaction", () => {
  test("normalizes statuses without fabricating terminal outcomes", () => {
    expect(normalizeDelegationStatus("queued")).toBe("queued");
    expect(normalizeDelegationStatus("in_progress")).toBe("running");
    expect(normalizeDelegationStatus("aborted")).toBe("cancelled");
    expect(normalizeDelegationStatus("mystery_state")).toBe("unknown");
  });

  test("creates linked retry attempts and redacts bearer tokens", () => {
    const base: DelegationRecord = {
      id: "del-1",
      attempt: 1,
      parentSessionId: "s-parent",
      parentSessionTitle: "Parent",
      targetSessionId: "s-sub",
      project: "/repo",
      prompt: "run task",
      status: "failed",
      timestamp: "2026-12-19T00:00:00Z",
    };
    const retry = buildRetryAttempt(base);
    expect(retry.attempt).toBe(2);
    expect(retry.status).toBe("queued");
    expect(retry.id).toContain("retry-2");

    const redacted = redactDelegationPayload("Authorization: Bearer secret_token api_key=abc");
    expect(redacted).not.toContain("secret_token");
    expect(redacted).not.toContain("abc");
  });
});
