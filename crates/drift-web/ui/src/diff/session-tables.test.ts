import { describe, expect, test } from "bun:test";
import { groupDelegationsBySession, withLiveDelegations } from "./session-tables";
import { newSession, type SessionState } from "../store/model";

function session(id: string, title: string, records: { id: string; title: string; status: "completed" | "in_progress" | "failed"; target?: string }[]): SessionState {
  const empty = newSession(id, title);
  const tools = Object.fromEntries(records.map((record) => [record.id, {
    id: record.id,
    title: record.title,
    toolKind: "other",
    status: record.status,
    input: record.target ? { sessionId: record.target } : undefined,
    content: [],
    startedAt: 0,
  }]));
  return { ...empty, items: records.map((record, i) => ({ kind: "tool" as const, key: `${id}:${i}`, id: record.id })), tools };
}

describe("groupDelegationsBySession", () => {
  test("keeps call targets grouped by parent session", () => {
    const groups = groupDelegationsBySession([
      session("s1", "Backend", [
        { id: "a", title: "delegate: API review", status: "in_progress", target: "child-1" },
        { id: "b", title: "subagent: tests", status: "completed" },
      ]),
      session("s2", "Frontend", [
        { id: "c", title: "delegate: UI polish", status: "failed", target: "child-2" },
      ]),
    ]);
    expect(groups.map(g => g.sessionTitle)).toEqual(["Backend", "Frontend"]);
    expect(groups.map(g => g.delegations.map(d => d.targetSessionId))).toEqual([["child-1", undefined], ["child-2"]]);
  });

  test("extracts the delegated prompt and canonical sub-session id under its parent", () => {
    const original = newSession("parent-1", "Release maintenance");
    const groups = groupDelegationsBySession([{ ...original,
      items: [{ kind: "tool", id: "call-1", key: "item-1" }],
      tools: { "call-1": { id: "call-1", title: "delegate", toolKind: "other",
        status: "completed", startedAt: 0, content: [],
        input: { prompt: "Review the release workflow\nCheck nightly tests" },
        output: { delegation_id: "1", sub_session_id: "parent-1-1" },
      } },
    }]);
    expect(groups[0]?.delegations[0]?.targetSessionId).toBe("parent-1-1");
    expect(groups[0]?.delegations[0]?.prompt).toContain("Review the release workflow");
  });
});

describe("withLiveDelegations", () => {
  const groups = [{ sessionId: "p", sessionTitle: "Parent", delegations: [
    { id: "c1", title: "delegate", status: "completed", targetSessionId: "p-1" },
    { id: "c2", title: "delegate", status: "completed", targetSessionId: "p-2" },
  ] }];
  const session = (id: string, parentSessionId: string, status: string) => ({
    id, title: "Delegation", cwd: "/tmp", updatedAt: "", delegate: true,
    delegation: { parentSessionId, status, prompt: "task" },
  });

  test("a started call takes the delegation state, and is unknown without one", () => {
    const [group] = withLiveDelegations(groups, [session("p-1", "p", "running")]);
    expect(group!.delegations.map(row => row.status)).toEqual(["running", "unknown"]);
  });

  test("lists a running delegation whose parent transcript is not loaded", () => {
    const out = withLiveDelegations([], [session("q-1", "q", "running")]);
    expect(out).toHaveLength(1);
    expect(out[0]!.delegations[0]).toMatchObject({ targetSessionId: "q-1", status: "running" });
  });
});
