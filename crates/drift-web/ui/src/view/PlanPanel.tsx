import { useEffect, useRef, useState } from "react";
import type { PlanItem } from "../acp/client";
import type { SessionState } from "../store/model";
import { t } from "../strings";
import { Button, EmptyState, Notice, PageAction, Section, Segments, Toolbar } from "./WorkspaceUI";

const filters = { open: "Open", in_progress: "In progress", closed: "Closed", all: "All" };
type Filter = keyof typeof filters;
type Group = { id: string; title: string; items: PlanItem[] | null };

export function filterPlans(groups: Group[], filter: Filter) {
  const counts = { open: 0, in_progress: 0, closed: 0, all: 0 };
  const visible = groups.flatMap(({ id, title, items }) => {
    const matches = items?.filter(({ status }) => {
      counts.all++;
      if (status === "closed") counts.closed++;
      else counts.open++;
      if (status === "in_progress") counts.in_progress++;
      return filter === "all" || (filter === "open" ? status !== "closed" : status === filter);
    });
    return matches?.length ? [{ id, title, items: matches }] : [];
  });
  return { counts, visible };
}

export function PlanPanel({ sessions, getPlan, onOpenSession }: {
  sessions: SessionState[];
  getPlan(id: string): Promise<PlanItem[]>;
  onOpenSession(id: string): void;
}) {
  const [filter, setFilter] = useState<Filter>("open");
  const [revision, refresh] = useState(0);
  const [plans, setPlans] = useState(new Map<string, PlanItem[] | null>());
  const [loading, setLoading] = useState(sessions.length > 0);
  // Refresh on session and plan activity without refetching for every streamed token.
  const version = JSON.stringify(sessions.map(s => [s.id, s.busy,
    Object.values(s.tools).filter(tool => tool.title.toLowerCase().includes("plan"))
      .map(tool => [tool.id, tool.status])]));
  const source = useRef({ sessions, getPlan });
  source.current = { sessions, getPlan };
  useEffect(() => {
    let cancelled = false;
    const { sessions, getPlan } = source.current;
    setLoading(sessions.length > 0);
    void Promise.all(sessions.map(async ({ id }) => {
      try { return [id, await getPlan(id)] as const; }
      catch { return [id, null] as const; }
    })).then(entries => {
      if (cancelled) return;
      setPlans(new Map(entries));
      setLoading(false);
    });
    return () => { cancelled = true; };
  }, [version, revision]);

  if (!sessions.length) return <EmptyState>Open a session to see its plan.</EmptyState>;
  const groups = sessions.map(({ id, title }) => ({ id, title: title || id, items: plans.get(id) ?? null }));
  const failed = groups.filter(group => group.items === null);
  const { counts, visible } = filterPlans(groups, filter);
  return <>
    <PageAction busy={loading} onClick={() => refresh(n => n + 1)}>Refresh plan</PageAction>
    <p className="workspace-description">Plan items from open sessions, grouped by session.</p>
    <Toolbar>
      <Segments label="Filter plan items">
        {(Object.keys(filters) as Filter[]).map(key =>
          <button key={key} type="button" aria-pressed={filter === key} onClick={() => setFilter(key)}>
            {filters[key]} ({counts[key]})
          </button>)}
      </Segments>
    </Toolbar>
    {loading && <p role="status">Loading plans…</p>}
    {!loading && failed.length > 0 && <Notice>Could not load plans for {failed.map(g => g.title).join(", ")}. Try Refresh plan.</Notice>}
    {!loading && !visible.length && failed.length < sessions.length &&
      <EmptyState>{counts.all ? "No " + filters[filter].toLowerCase() + " plan items." : t.noPlanItems}</EmptyState>}
    {visible.map(group => <Section key={group.id} title={group.title} note={group.id === group.title ? undefined : group.id}>
      <ol className="plan-items">
        {group.items.map(item => <li key={item.id}>
          <span>{item.content}</span>
          <strong data-status={item.status}>{item.status === "in_progress" ? "In progress" : item.status === "closed" ? "Closed" : "Open"}</strong>
        </li>)}
      </ol>
      <Button compact aria-label={"Open session " + group.title} onClick={() => onOpenSession(group.id)}>Open session</Button>
    </Section>)}
  </>;
}
