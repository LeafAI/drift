import { useEffect, useMemo, useRef, useState } from "react";
import type { ProviderListResult, ScheduledTimer } from "../acp/client";
import type { SessionSummary } from "../acp/types";
import { groupDelegationsBySession } from "../diff/session-tables";
import type { ThemePreference } from "../lib/theme";
import type { AppState } from "../store/model";
import { DelegationsPanel } from "./DelegationsPanel";
import { pageTitle, type NavPage } from "./navigation";

interface Props {
  page: Exclude<NavPage, "chat">;
  app: AppState;
  approvalsCount: number;
  providers: ProviderListResult | null;
  theme: ThemePreference;
  onThemeChange(theme: ThemePreference): void;
  speechEnabled: boolean;
  speechSupported: boolean;
  onSpeechChange(enabled: boolean): void;
  onOpenSession(id: string): void;
  onNewSession(): void;
  onDeleteSession(id: string): void;
  onOpenProviderDialog(): void;
  onSetMode(id: string, mode: string): void;
  getScheduler(sessionId: string): Promise<ScheduledTimer[]>;
}

type TimerGroup = { session: SessionSummary; timers: ScheduledTimer[] };

function upcoming(when: string | null): number {
  return when ? Date.parse(when) || Number.POSITIVE_INFINITY : Number.POSITIVE_INFINITY;
}

/** A live read-only view; never treats historical tool calls as scheduled timers. */
export function useWorkspaceTimers(page: NavPage, sessions: readonly SessionSummary[], getScheduler: Props["getScheduler"]) {
  const [groups, setGroups] = useState<TimerGroup[]>([]);
  const [loading, setLoading] = useState(false);
  const [failures, setFailures] = useState(0);
  const getter = useRef(getScheduler);
  getter.current = getScheduler;
  // Closed sessions have no running wakeups. Reading open/active sessions also
  // bounds the number of requests when a user has a large session history.
  const active = sessions.filter((session) => session.active);
  const ids = active.map((session) => session.id).join("\u0000");
  useEffect(() => {
    if (page !== "overview" && page !== "scheduler") return;
    const selected = active;
    let alive = true;
    let busy = false;
    const refresh = async () => {
      if (busy || document.visibilityState === "hidden") return;
      busy = true;
      setLoading(true);
      const results = await Promise.allSettled(selected.map(async (session) => ({ session, timers: await getter.current(session.id) })));
      if (alive) {
        setGroups(results.flatMap((result): TimerGroup[] => result.status === "fulfilled" ? [result.value] : []));
        setFailures(results.filter((result) => result.status === "rejected").length);
        setLoading(false);
      }
      busy = false;
    };
    void refresh();
    const timer = setInterval(() => void refresh(), 15000);
    const onVisible = () => { if (document.visibilityState === "visible") void refresh(); };
    document.addEventListener("visibilitychange", onVisible);
    return () => { alive = false; clearInterval(timer); document.removeEventListener("visibilitychange", onVisible); };
  }, [page, ids]);
  return { groups, loading, failures };
}

function formatDate(value: string): string {
  const ms = Date.parse(value);
  return Number.isFinite(ms) ? new Date(ms).toLocaleString() : "Unknown time";
}

export function projectGroups(sessions: readonly SessionSummary[]) {
  const byPath = new Map<string, SessionSummary[]>();
  for (const session of sessions) {
    const path = session.cwd || "Unknown directory";
    byPath.set(path, [...(byPath.get(path) ?? []), session]);
  }
  return Array.from(byPath, ([path, items]) => ({ path, items }))
    .sort((a, b) => b.items.length - a.items.length || a.path.localeCompare(b.path));
}

function SessionRows({ sessions, onOpenSession, onDeleteSession, showDelete = false }: {
  sessions: readonly SessionSummary[];
  onOpenSession(id: string): void;
  onDeleteSession?(id: string): void;
  showDelete?: boolean;
}) {
  return sessions.length ? (
    <div className="workspace-session-list">
      {sessions.map((session) => (
        <div className="workspace-session-row" key={session.id}>
          <span className={`workspace-session-dot${session.active ? " live" : ""}`} aria-hidden="true" />
          <button type="button" className="workspace-session-open" onClick={() => onOpenSession(session.id)}>
            <strong>{session.title}</strong>
            <small title={session.cwd}>{session.cwd || "No working directory"}</small>
          </button>
          {session.active && <span className="workspace-label">Active</span>}
          <button type="button" className="workspace-soft-action" onClick={() => onOpenSession(session.id)}>Open</button>
          {showDelete && onDeleteSession && <button type="button" className="workspace-soft-action danger"
            aria-label={`Delete ${session.title}`} onClick={() => { if (confirm(`Delete ${session.title}? This cannot be undone.`)) onDeleteSession(session.id); }}>Delete</button>}
        </div>
      ))}
    </div>
  ) : <p className="workspace-empty">No matching sessions. Create a new session to get started.</p>;
}

function Section({ title, note, children }: { title: string; note?: string; children: React.ReactNode }) {
  return <section className="workspace-card"><header><h2>{title}</h2>{note && <span>{note}</span>}</header><div className="workspace-card-body">{children}</div></section>;
}

function Timers({ groups, loading, failures, onOpenSession }: {
  groups: readonly TimerGroup[]; loading: boolean; failures: number; onOpenSession(id: string): void;
}) {
  const active = groups.filter((group) => group.timers.length > 0);
  return <div className="workspace-timer-groups">
    {failures > 0 && <div className="workspace-warning" role="status">Unable to load timers for {failures} {failures === 1 ? "session" : "sessions"}. Results may be incomplete.</div>}
    {active.length === 0 && <p className="workspace-empty">{loading ? "Loading scheduled timers…" : "No running scheduled timers in active sessions."}</p>}
    {active.map((group) => <section key={group.session.id} className="workspace-timer-group">
      <header><button type="button" onClick={() => onOpenSession(group.session.id)}>{group.session.title}</button><span>{group.timers.length} timers</span></header>
      <div className="workspace-timer-list">
        {[...group.timers].sort((a, b) => upcoming(a.nextRunAt) - upcoming(b.nextRunAt)).map((timer) => (
          <div key={timer.id} className="workspace-timer-row">
            <span className="workspace-timer-clock" aria-hidden="true">◷</span>
            <div><strong>{timer.reason}</strong><small>{timer.nextRunAt ? formatDate(timer.nextRunAt) : "Running now"} · {timer.recurring ? "Recurring" : "One-time"}{timer.recurring && timer.intervalSeconds ? ` · every ${timer.intervalSeconds}s` : ""}</small></div>
            <span className="workspace-label">{timer.status}</span>
          </div>
        ))}
      </div>
    </section>)}
  </div>;
}

export function WorkspacePage(props: Props) {
  const { page, app, providers, theme, onThemeChange, onOpenSession, onNewSession, onDeleteSession, getScheduler } = props;
  const [search, setSearch] = useState("");
  const [sessionFilter, setSessionFilter] = useState<"all" | "active">("all");
  const { groups: timerGroups, loading, failures } = useWorkspaceTimers(page, app.sessions, getScheduler);
  const delegations = useMemo(() => groupDelegationsBySession(Object.values(app.open)), [app.open]);
  const delegationCount = delegations.reduce((n, group) => n + group.delegations.length, 0);
  const runningCount = Object.values(app.open).filter((s) => s.busy).length;
  const filtered = app.sessions.filter((s) => (sessionFilter === "all" || s.active) &&
    `${s.title} ${s.cwd} ${s.id}`.toLowerCase().includes(search.toLowerCase()));
  const projects = projectGroups(app.sessions);
  const timerCount = timerGroups.reduce((n, group) => n + group.timers.length, 0);
  const current = app.activeId ? app.open[app.activeId] : null;

  return <div className="workspace-page" data-page={page}>
    <header className="workspace-page-heading">
      <div><span className="workspace-overline">DRIFT WORKSPACE</span><h1>{pageTitle(page)}</h1></div>
      <button type="button" className="workspace-primary" onClick={onNewSession}>+ New session</button>
    </header>
    {page === "overview" && <>
      <div className="workspace-stats">
        {[
          { label: "Sessions", value: app.sessions.length, hint: "Available" },
          { label: "Running agents", value: runningCount, hint: "Loaded sessions" },
          { label: "Pending approvals", value: props.approvalsCount, hint: "Action needed" },
          { label: "Scheduled timers", value: timerCount, hint: "Active sessions" },
        ].map((stat) => <div className="workspace-stat" key={stat.label}><span>{stat.label}</span><strong>{stat.value}</strong><small>{stat.hint}</small></div>)}
      </div>
      <div className="workspace-dashboard-grid">
        <Section title="Recent sessions" note={`${app.sessions.length} total`}><SessionRows sessions={app.sessions.slice(0, 6)} onOpenSession={onOpenSession} /></Section>
        <Section title="Upcoming timers" note={loading ? "Refreshing…" : `${timerCount} scheduled`}>
          <Timers groups={timerGroups} loading={loading} failures={failures} onOpenSession={onOpenSession}/>
        </Section>
        <Section title="Delegations" note={`${delegationCount} calls in loaded sessions`}>
          <p className="workspace-description">Delegations are associated with the session that created them.</p>
          {delegations.length ? delegations.map((g) => <div className="workspace-compact-row" key={g.sessionId}><button onClick={() => onOpenSession(g.sessionId)}>{g.sessionTitle}</button><span>{g.delegations.length}</span></div>) : <p className="workspace-empty">No delegations in loaded sessions.</p>}
        </Section>
      </div>
    </>}
    {page === "sessions" && <Section title="All sessions" note={`${filtered.length} of ${app.sessions.length}`}>
      <div className="workspace-toolbar"><input type="search" aria-label="Search all sessions" placeholder="Search sessions or working directories" value={search} onChange={(e) => setSearch(e.target.value)}/>
        <div className="workspace-segments" role="group" aria-label="Session filter">
          <button type="button" aria-pressed={sessionFilter === "all"} onClick={() => setSessionFilter("all")}>All</button>
          <button type="button" aria-pressed={sessionFilter === "active"} onClick={() => setSessionFilter("active")}>Active</button>
        </div>
      </div>
      <SessionRows sessions={filtered} onOpenSession={onOpenSession} onDeleteSession={onDeleteSession} showDelete />
    </Section>}
    {page === "scheduler" && <Section title="Scheduled wakeups" note={`${timerCount} running`}>
      <p className="workspace-description">Live scheduled timers across active sessions. Refreshes while this page is visible. Use <code>schedule_wakeup</code> in a session to create one; cancellation is available with <code>/task cancel</code>.</p>
      <Timers groups={timerGroups} loading={loading} failures={failures} onOpenSession={onOpenSession}/>
    </Section>}
    {page === "delegations" && <>
      <p className="workspace-description">Delegated tool calls from loaded sessions, grouped by their parent sessions. Open a session to load additional history.</p>
      <div className="workspace-delegations"><DelegationsPanel groups={delegations} /></div>
    </>}
    {page === "projects" && <Section title="Working directories" note={`${projects.length} projects`}>
      {projects.length ? projects.map((project) => <div key={project.path} className="workspace-project">
        <div className="workspace-project-heading"><strong title={project.path}>{project.path}</strong><span>{project.items.length} sessions</span></div>
        <SessionRows sessions={project.items} onOpenSession={onOpenSession}/>
      </div>) : <p className="workspace-empty">Projects appear here when sessions are created within working directories.</p>}
    </Section>}
    {page === "providers" && <Section title="Configured providers" note={providers ? `${providers.providers.length} configured` : "Unavailable"}>
      <p className="workspace-description">Providers are read from Drift's server configuration. Use the existing provider dialog to change the model for a selected session or create a session with a different provider.</p>
      <div className="workspace-provider-list">
        {(providers?.providers ?? []).map((p) => <div className="workspace-provider-row" key={p.name}><span className="workspace-provider-symbol">◈</span><div><strong>{p.name}</strong><small>{p.providerType} · {p.model}</small></div>{p.isDefault && <span className="workspace-label">Default</span>}</div>)}
      </div>
      {!providers && <p className="workspace-empty">Provider information is not available from the connected server.</p>}
      <button type="button" className="workspace-secondary" onClick={props.onOpenProviderDialog}>{current ? "Switch session provider" : "Create session with provider"}</button>
    </Section>}
    {page === "settings" && <div className="workspace-settings">
      <Section title="Appearance" note="Saved in this browser"><p className="workspace-description">Theme</p>
        <div className="workspace-segments" role="group" aria-label="Theme preference">{(["system", "light", "dark"] as const).map((v) => <button key={v} type="button" aria-pressed={theme === v} onClick={() => onThemeChange(v)}>{v.charAt(0).toUpperCase() + v.slice(1)}</button>)}</div>
      </Section>
      <Section title="Voice" note={props.speechSupported ? "Browser" : "Unavailable"}><label className="workspace-setting-row"><span>Speak assistant responses</span><input type="checkbox" disabled={!props.speechSupported} checked={props.speechEnabled} onChange={(e) => props.onSpeechChange(e.target.checked)}/></label></Section>
      <Section title="Session permissions"><p className="workspace-description">Permission mode is set per session. Approval requests remain explicit.</p>
        {current?.modes ? <label className="workspace-setting-row"><span>{current.title}</span><select aria-label="Selected session permission mode" value={current.modes.current} disabled={current.busy} onChange={(e) => props.onSetMode(current.id, e.target.value)}>{current.modes.available.map((m) => <option key={m.id} value={m.id}>{m.name}</option>)}</select></label>
          : <p className="workspace-empty">Open a session with available permission modes to change its setting.</p>}
      </Section>
    </div>}
    {page === "agents" && <Section title="Agents & remote peers" note="ACP"><p className="workspace-description">Drift supports local delegations and outbound ACP peers. The current Web API does not expose a global peer inventory, so this page shows the loaded delegation activity without claiming to list connections.</p>
      <div className="workspace-inline-metrics"><span>{delegationCount} observed delegations</span><span>{runningCount} running agent sessions</span></div>
      {delegations.length ? <DelegationsPanel groups={delegations}/> : <p className="workspace-empty">No delegations in loaded sessions. Use the <code>agent_peers</code> tool in a chat to inspect outbound connections.</p>}
    </Section>}
    {page === "skills" && <Section title="Agent skills" note="Local configuration"><p className="workspace-description">Drift supports shared, symlink-friendly skills under <code>~/.agents/skills/</code>. An installed-skill inventory API is not exposed to Drift Web yet.</p>
      <p className="workspace-empty">Skill management remains in the local filesystem. This page will show installed skills when server discovery support is added.</p>
    </Section>}
    {page === "mcp" && <Section title="MCP integrations" note="External tools"><p className="workspace-description">External MCP servers provide tools to Drift agent sessions. Server inventories and connection controls are not yet exposed through the Web API.</p>
      <p className="workspace-empty">MCP connections are configured for the agent runtime. This page will show connection status and available tools when the server exposes that data.</p>
    </Section>}
  </div>;
}
