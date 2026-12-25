import { Button, Notice, PageAction, Section, WorkspaceShell } from "./WorkspaceUI";
import { useEffect, useMemo, useRef, useState } from "react";
import type { PlanItem, ProjectRecord, ProviderListResult, ScheduledTimer, WorkspaceInventory } from "../acp/client";
import type { SessionSummary } from "../acp/types";
import { groupDelegationsBySession, mergeDelegationGroups, withLiveDelegations } from "../diff/session-tables";
import type { ThemePreference } from "../lib/theme";
import type { AppState } from "../store/model";
import { DelegationsLifecyclePanel, type DelegationRecord, type DelegationStatus } from "./DelegationsLifecyclePanel";
import { SettingsPanel } from "./SettingsPanel";
import { OverviewPanel } from "./OverviewPanel";
import { PeersPanel } from "./PeersPanel";
import { McpServersPanel } from "./McpServersPanel";
import { SkillsPanel } from "./SkillsPanel";
import { ProvidersModelsPanel } from "./ProvidersModelsPanel";
import { SessionsPanel } from "./SessionsPanel";
import { ProjectsPanel } from "./ProjectsPanel";
import { ProjectDetailView } from "./ProjectDetailView";
import { PlanPanel } from "./PlanPanel";
import { SchedulerPanel, type ManagedSchedule, type ScheduleStatus } from "./SchedulerPanel";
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
  onNavigate(page: NavPage): void;
  onOpenSession(id: string): void;
  onNewSession(folder?: string): void;
  registeredProjects?: readonly ProjectRecord[];
  selectedProjectId?: string | null;
  projectDetailLoading?: boolean;
  projectDetailError?: string | null;
  onSelectProject?(projectId: string | null): void;
  onRetryProjectDetail?(): void;
  onOpenCreateProject?(initialDirectory?: string): void;
  onOpenEditProject?(project: ProjectRecord): void;
  onToggleArchiveProject?(project: ProjectRecord): void;
  onOpenDiscoverProjects?(): void;
  onConfigureProject?(project: ProjectRecord): void;
  onNewSessionWithProject?(folder: string, projectId: string): void;
  onDeleteSession(id: string): void;
  onOpenProviderDialog(): void;
  onSetMode(id: string, mode: string): void;
  getPlan(sessionId: string): Promise<PlanItem[]>;
  getScheduler(sessionId: string): Promise<ScheduledTimer[]>;
  onCreateSchedule?(schedule: ManagedSchedule): Promise<void>;
  onUpdateSchedule?(schedule: ManagedSchedule, status?: ScheduleStatus): Promise<void>;
  onTriggerSchedule?(schedule: ManagedSchedule, occurrenceKey: string): Promise<void>;
  onCreateDelegation?(record: DelegationRecord): Promise<void>;
  onTransitionDelegation?(id: string, nextStatus: DelegationStatus, note: string): Promise<void>;
  onRetryDelegation?(prev: DelegationRecord, attempt: DelegationRecord): Promise<void>;
  refreshSummary?(): Promise<void>;
  getHistory?(ids: string[]): Promise<{ groups: ReturnType<typeof groupDelegationsBySession>; scanned: number }>;
  getInventory?(sessionId?: string | null): Promise<WorkspaceInventory>;
}

type TimerGroup = { session: SessionSummary; timers: ScheduledTimer[] };

function upcoming(when: string | null): number {
  return when ? Date.parse(when) || Number.POSITIVE_INFINITY : Number.POSITIVE_INFINITY;
}

/** A live read-only view; never treats historical tool calls as scheduled timers. */
export function useWorkspaceTimers(page: NavPage, sessions: readonly SessionSummary[], getScheduler: Props["getScheduler"]) {
  const [revision, refresh] = useState(0);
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
  }, [page, ids, revision]);
  return { groups, loading, failures, refresh: () => refresh(n => n + 1) };
}

/** Read-only inventory requests are scoped to a visible session and refreshed
 * on page entry, then periodically while the browser is visible. */
export function useLiveInventory(page: NavPage, sessionId: string | null, getInventory: Props["getInventory"]) {
  const [revision, refresh] = useState(0);
  const [data, setData] = useState<WorkspaceInventory | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const getter = useRef(getInventory);
  getter.current = getInventory;
  useEffect(() => {
    if (!["overview", "agents", "skills", "mcp"].includes(page)) return;
    setData(null); setLoading(false); setError(null);
    if (!getter.current) return;
    let active = true;
    let busy = false;
    const load = async () => {
      if (busy || document.visibilityState === "hidden" || !getter.current) return;
      busy = true;
      setLoading(true);
      try {
        const inventory = await getter.current(sessionId);
        if (active) { setData(inventory); setError(null); }
      } catch (err) {
        if (active) {
          const msg = err instanceof Error ? err.message : String(err);
          if (!sessionId && /sessionId is required/i.test(msg)) {
            setError(null);
          } else {
            setError("Unable to load integration data from this server.");
          }
        }
      } finally {
        if (active) setLoading(false);
        busy = false;
      }
    };
    void load();
    const interval = setInterval(() => void load(), 20000);
    const visible = () => { if (document.visibilityState === "visible") void load(); };
    document.addEventListener("visibilitychange", visible);
    return () => { active = false; clearInterval(interval); document.removeEventListener("visibilitychange", visible); };
  }, [page, sessionId, revision]);
  return { data, loading, error, refresh: () => refresh(n => n + 1) };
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
  const [showArchived, setShowArchived] = useState(false);
  const { groups: timerGroups, loading, failures, refresh: refreshTimers } = useWorkspaceTimers(page, app.sessions, getScheduler);
  const [history, setHistory] = useState<ReturnType<typeof groupDelegationsBySession>>([]);
  const [historyStatus, setHistoryStatus] = useState("");
  const [scanning, setScanning] = useState(false);
  const scan = useRef(0);
  useEffect(() => () => { scan.current++; }, []);
  const scanHistory = async () => {
    if (!props.getHistory) return;
    const token = ++scan.current;
    // An open session is read from what is loaded, unless only the end of its history is:
    // the calls before that are known to the server alone.
    const ids = app.sessions.filter(s => !app.open[s.id] || app.open[s.id]?.history?.hasMore).map(s => s.id);
    setScanning(true);
    setHistory([]);
    let count = 0;
    try {
      for (let i = 0; i < ids.length; i += 64) {
        setHistoryStatus("Checking saved sessions · " + i + " / " + ids.length);
        const batch = await props.getHistory(ids.slice(i, i + 64));
        if (token !== scan.current) return;
        count += batch.scanned;
        setHistory(prev => [...prev, ...batch.groups]);
      }
      setHistoryStatus("Checked " + count + " saved sessions · " + (ids.length - count) + " unavailable");
    } catch { setHistoryStatus("History incomplete. Retry the scan."); }
    finally { if (token === scan.current) setScanning(false); }
  };
  const delegations = useMemo(() => {
    const visible = new Set(app.sessions.map(s => s.id));
    const scanned = history.filter(g => visible.has(g.sessionId) && (!app.open[g.sessionId] || app.open[g.sessionId]?.history?.hasMore));
    return withLiveDelegations(mergeDelegationGroups(groupDelegationsBySession(Object.values(app.open)), scanned), app.sessions);
  }, [app.open, app.sessions, history]);
  const delegationCount = delegations.reduce((n, group) => n + group.delegations.length, 0);
  // Delegations are reached from the Delegations page, not the session lists.
  const listed = app.sessions.filter((s) => !s.delegate);
  const runningCount = Object.values(app.open).filter((s) => s.busy).length;
  const filtered = listed.filter((s) => (sessionFilter === "all" || s.active) &&
    `${s.title} ${s.cwd} ${s.id}`.toLowerCase().includes(search.toLowerCase()));
  const projects = projectGroups(listed);
  const timerCount = timerGroups.reduce((n, group) => n + group.timers.length, 0);
  const current = app.activeId ? app.open[app.activeId] : null;
  const cwd = app.sessions.find(s => s.id === app.activeId)?.cwd;
  const project = props.registeredProjects?.find(p => p.canonicalDir === cwd);
  const defaults = <section className="workspace-card workspace-defaults-card" aria-label="Provider defaults">
    <h3>Provider defaults</h3>
    <p>Workspace · {providers ? [providers.defaultProvider, providers.defaultModel].filter(Boolean).join(" / ") || "Unset" : "Unavailable"}</p>
    {project ? <>
      <p>{project.name} · {project.config?.defaultProvider || "Inherited provider"} / {project.config?.defaultModel || "Inherited model"}</p>
      {props.onConfigureProject && <button type="button" className="workspace-soft-action"
        onClick={() => props.onConfigureProject?.(project)}>Configure project</button>}
    </> : <button type="button" className="workspace-soft-action" onClick={() => props.onNavigate("projects")}>
      Manage defaults in Projects
    </button>}
  </section>;
  const inventorySessionId = app.activeId ?? app.sessions.find((s) => s.active)?.id ?? null;
  const { data: inventory, loading: inventoryLoading, error: inventoryError, refresh: refreshInventory } = useLiveInventory(page, inventorySessionId, props.getInventory);
  const inventoryHint = inventoryError ?? (!inventorySessionId ? "Open a session to view its integrations." : inventoryLoading ? "Loading live integrations…" : "No integrations found.");

  return <div className="workspace-page" data-page={page}>
    <WorkspaceShell title={pageTitle(page)} action={page === "sessions" ?
      <Button variant="primary" onClick={() => onNewSession()}>+ New session</Button> : undefined}>
    {!inventorySessionId && !inventory && !inventoryLoading && ["skills", "agents", "mcp"].includes(page) &&
      <Notice>{inventoryError ?? "This server is running in authenticated mode. Open a session to view its project-scoped skills, MCP servers, and peers (add your username to web.auth.host_owners in ~/.drift/config.yaml to view host-global ~/.drift/mcp.yaml, ~/.claude/skills/, and ~/.agents/skills/)."}</Notice>}
    {inventory && inventory.warnings.length > 0 && <div className="workspace-warning" role="status">Partial integration data: {inventory.warnings.join("; ")}</div>}
    {page === "overview" && <OverviewPanel
      refreshSummary={async () => {
        refreshTimers();
        refreshInventory();
        await props.refreshSummary?.();
      }}
      sessions={listed}
      registeredProjects={props.registeredProjects ?? []}
      sessionGroups={projects}
      delegations={delegations}
      providers={providers}
      inventory={inventory}
      pendingApprovalsCount={props.approvalsCount}
      scheduledTimersCount={timerCount}
      timerFailures={failures}
      onNavigate={props.onNavigate}
      onOpenSession={onOpenSession}
      onNewSession={onNewSession}
    />}
    {page === "sessions" && <Section title="All sessions" note={`${listed.length} total`}>
      <SessionsPanel
        sessions={listed}
        activeId={app.activeId}
        onOpenSession={onOpenSession}
        onNewSession={onNewSession}
        onDeleteSession={onDeleteSession}
      />
    </Section>}
    {page === "plan" && <PlanPanel sessions={Object.values(app.open)} getPlan={props.getPlan} onOpenSession={onOpenSession} />}
    {page === "scheduler" && <Section title="Scheduler management" note={`${timerCount} running`}>
      <SchedulerPanel
        sessions={listed}
        projects={props.registeredProjects}
        timersBySession={new Map(timerGroups.map((g) => [g.session.id, g.timers]))}
        loading={loading}
        failures={failures}
        onOpenSession={onOpenSession}
        onRefresh={refreshTimers}
        onCreateSchedule={props.onCreateSchedule}
        onUpdateSchedule={props.onUpdateSchedule}
        onTriggerSchedule={props.onTriggerSchedule}
      />
    </Section>}
    {page === "delegations" && <>
      <p className="workspace-description">Loaded sessions update live. Scan saved sessions for up to 100 calls per session without opening them. Histories over 8 MiB are skipped.</p>
      {props.getHistory && <PageAction busy={scanning} onClick={scanHistory}>Scan saved sessions</PageAction>}
      {historyStatus && <p className="workspace-description" role="status">{historyStatus}</p>}
      <Section title="Delegations" note={`${delegationCount} ${delegationCount === 1 ? "record" : "records"} · ${delegations.length} ${delegations.length === 1 ? "parent session" : "parent sessions"}`}>
        <DelegationsLifecyclePanel
          groups={delegations}
          onOpenSession={onOpenSession}
          onCreateDelegation={props.onCreateDelegation}
          onTransitionDelegation={props.onTransitionDelegation}
          onRetryDelegation={props.onRetryDelegation}
        />
      </Section>
    </>}
    {page === "projects" && props.selectedProjectId ? (
      <ProjectDetailView
        project={(props.registeredProjects ?? []).find((p) => p.id === props.selectedProjectId) ?? null}
        sessions={listed}
        openIds={new Set(Object.keys(app.open))}
        loading={props.projectDetailLoading}
        error={props.projectDetailError}
        onBack={() => props.onSelectProject?.(null)}
        onRetry={props.onRetryProjectDetail}
        onNewSession={onNewSession}
        onOpenSession={onOpenSession}
        onEdit={props.onOpenEditProject}
        onToggleArchive={props.onToggleArchiveProject}
        onConfigure={props.onConfigureProject}
      />
    ) : page === "projects" && (() => {
      const regActive = (props.registeredProjects ?? []).filter((p) => !p.archived).length;
      const regArchived = (props.registeredProjects ?? []).filter((p) => p.archived).length;
      const regPaths = new Set((props.registeredProjects ?? []).map((p) => p.canonicalDir));
      const unregistered = projects.filter((g) => !regPaths.has(g.path)).length;
      const note = `${regActive} registered · ${regArchived} archived · ${unregistered} unregistered`;
      return <Section title="Projects & folders" note={note}>
        <ProjectsPanel
          registeredProjects={props.registeredProjects ?? []}
          sessionGroups={projects}
          onSelectProject={props.onSelectProject}
          onOpenCreateProject={props.onOpenCreateProject}
          onOpenDiscoverProjects={props.onOpenDiscoverProjects}
          onOpenEditProject={props.onOpenEditProject}
          onToggleArchiveProject={props.onToggleArchiveProject}
          onConfigureProject={props.onConfigureProject}
          onNewSession={onNewSession}
          onNewSessionWithProject={props.onNewSessionWithProject}
          onOpenSession={onOpenSession}
        />
      </Section>;
    })()}
    {page === "providers" && <Section title="Providers & models" note={providers ? `${providers.providers.length} configured` : "Unavailable"}>
      {defaults}
      <ProvidersModelsPanel
        providers={providers}
        hasActiveSession={Boolean(current)}
        onOpenProviderDialog={props.onOpenProviderDialog}
      />
    </Section>}
    {page === "settings" && <SettingsPanel defaults={defaults}
      theme={theme}
      onThemeChange={onThemeChange}
      speechSupported={props.speechSupported}
      speechEnabled={props.speechEnabled}
      onSpeechChange={props.onSpeechChange}
      currentSession={current}
      onSetMode={props.onSetMode}
    />}
    {page === "agents" && <Section title="Agents & peers" note={inventory ? `${inventory.peers.length} peers` : "ACP"}>
      <PeersPanel
        inventory={inventory}
        hasSession={Boolean(inventorySessionId)}
        loading={inventoryLoading}
        error={inventoryError}
        onRefresh={refreshInventory}
      />
    </Section>}
    {page === "skills" && <Section title="Discovered skills" note={inventory ? `${inventory.skills.length} available` : "Local / plugins"}>
      <SkillsPanel
        inventory={inventory}
        hasSession={Boolean(inventorySessionId)}
        loading={inventoryLoading}
        error={inventoryError}
        onRefresh={refreshInventory}
      />
    </Section>}
    {page === "mcp" && <Section title="MCP servers and tools" note={inventory ? `${inventory.mcpServers.length} servers` : "Inventory unavailable"}>
      <McpServersPanel
        inventory={inventory}
        hasSession={Boolean(inventorySessionId)}
        loading={inventoryLoading}
        error={inventoryError}
        onRefresh={refreshInventory}
      />
    </Section>}
    </WorkspaceShell>
  </div>;
}
