import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { groupDelegationsBySession } from "../diff/session-tables";
import { newSession, type SessionState } from "../store/model";
import { DelegationsPanel } from "./DelegationsPanel";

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

describe("DelegationsPanel", () => {
  test("renders clearly separated session groups with their own counts, bordered tables and statuses", () => {
    const groups = groupDelegationsBySession([
      session("s1", "Backend", [
        { id: "a", title: "delegate: API review", status: "in_progress", target: "child-1" },
        { id: "b", title: "subagent: tests", status: "completed" },
      ]),
      session("s2", "Frontend", [
        { id: "c", title: "delegate: UI polish", status: "failed", target: "child-2" },
      ]),
    ]);
    const html = renderToStaticMarkup(<DelegationsPanel groups={groups} />);
    expect(groups).toHaveLength(2);
    expect(html.match(/class="delegation-group"/g)).toHaveLength(2);
    expect(html.match(/class="delegation-table"/g)).toHaveLength(2);
    expect(html).toContain("3 delegations · 2 sessions");
    expect(html).toContain("Backend");
    expect(html).toContain("Frontend");
    expect(html).toContain("child-1");
    expect(html).toContain("child-2");
    expect(html).toContain('class="delegation-status running"');
    expect(html).toContain('class="delegation-status success"');
    expect(html).toContain('class="delegation-status failed"');
    expect(html).toContain("in progress");
    expect(html).toContain('data-session="s1"');
    expect(html).toContain('data-session="s2"');
  });

  test("shows the delegated prompt and canonical sub-session id under its parent", () => {
    const original = newSession("parent-1", "Release maintenance");
    const groups = groupDelegationsBySession([{ ...original,
      items: [{ kind: "tool", id: "call-1", key: "item-1" }],
      tools: { "call-1": { id: "call-1", title: "delegate", toolKind: "other",
        status: "completed", startedAt: 0, content: [],
        input: { prompt: "Review the release workflow\nCheck nightly tests" },
        output: { delegation_id: "1", sub_session_id: "parent-1-1" },
      } },
    }]);
    const html = renderToStaticMarkup(<DelegationsPanel groups={groups} />);
    expect(groups).toHaveLength(1);
    expect(groups[0]!.delegations[0]!.targetSessionId).toBe("parent-1-1");
    expect(html).toContain("Parent session");
    expect(html).toContain("Release maintenance");
    expect(html).toContain("Review the release workflow");
    expect(html).toContain("parent-1-1");
    expect(html).toContain("Call status");
    expect(html).toContain("1 delegation");
    expect(html).not.toContain("Check nightly tests</span>");
  });

  test("empty state remains helpful, and text values are escaped", () => {
    const empty = renderToStaticMarkup(<DelegationsPanel groups={[]} />);
    expect(empty).toContain("No delegation sessions yet.");
    expect(empty).toContain("0 delegations · 0 sessions");
    const groups = groupDelegationsBySession([
      session("a", "<script>bad</script>", [{ id: "d", title: "delegate: <unsafe>", status: "completed" }]),
    ]);
    const html = renderToStaticMarkup(<DelegationsPanel groups={groups} />);
    expect(html).not.toContain("<script>");
    expect(html).toContain("&lt;script&gt;");
    expect(html).toContain("&lt;unsafe&gt;");
    expect(html).toContain("1 delegation · 1 session");
    expect(html).toContain("No target session");
  });
});
