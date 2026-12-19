import { describe, expect, test } from "bun:test";
import { computeOverviewMetrics } from "./OverviewPanel";

describe("OverviewPanel authoritative metrics and partial failure handling", () => {
  test("computes owner counts and leaves cost unestimated when unrecorded", () => {
    const m = computeOverviewMetrics({
      registeredProjects: [{ id: "p1", name: "Drift", path: "/repo", archived: false }],
      sessionGroupsCount: 1,
      sessions: [
        { id: "s1", title: "Active", active: true, cwd: "/repo" },
        { id: "s2", title: "Hist", active: false, cwd: "/repo" },
      ],
      pendingApprovalsCount: 1,
      scheduledTimersCount: 2,
      delegations: [{ sessionId: "s1", sessionTitle: "Active", delegations: [{ id: "d1", title: "t", status: "running" }] }],
      providers: { providers: [{ id: "openai", name: "OpenAI", configured: true }] },
      inventory: { mcpServers: [{ name: "ctx", status: "connected" }], skills: [], peers: [] },
      timerFailures: 0,
      lastRefreshMs: 100_000,
      nowMs: 105_000,
    });
    expect(m.projectsCount).toBe(1);
    expect(m.activeSessionsCount).toBe(1);
    expect(m.pendingApprovalsCount).toBe(1);
    expect(m.scheduledTimersCount).toBe(2);
    expect(m.delegationsCount).toBe(1);
    expect(m.healthyIntegrations).toBe(2);
    expect(m.recordedCostUsd).toBeNull();
    expect(m.stale).toBe(false);
    expect(m.partialFailure).toBe(false);
  });

  test("marks partial failure and staleness without dropping available counts", () => {
    const m = computeOverviewMetrics({
      registeredProjects: [],
      sessionGroupsCount: 2,
      sessions: [],
      pendingApprovalsCount: 0,
      scheduledTimersCount: 0,
      delegations: [],
      providers: null,
      inventory: null,
      timerFailures: 1,
      lastRefreshMs: null,
      nowMs: 500_000,
    });
    expect(m.projectsCount).toBe(2);
    expect(m.partialFailure).toBe(true);
    expect(m.stale).toBe(true);
  });
});
