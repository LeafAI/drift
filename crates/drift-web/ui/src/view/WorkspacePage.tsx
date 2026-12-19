import { useEffect, useMemo, useRef, useState } from "react";
import type { ProjectRecord, ProviderListResult, ScheduledTimer, WorkspaceInventory } from "../acp/client";
import type { SessionSummary } from "../acp/types";
import { groupDelegationsBySession } from "../diff/session-tables";
import type { ThemePreference } from "../lib/theme";
import type { AppState } from "../store/model";
import { DelegationsPanel } from "./DelegationsPanel";
import { ProjectDetailView } from "./ProjectDetailView";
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
  getScheduler(sessionId: string): Promise<ScheduledTimer[]>;
  getInventory?(sessionId: string): Promise<WorkspaceInventory>;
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

/** Read-only inventory requests are scoped to a visible session and refreshed
 * on page entry, then periodically while the browser is visible. */
export function useLiveInventory(page: NavPage, sessionId: string | null, getInventory: Props["getInventory"]) {
  const [data, setData] = useState<WorkspaceInventory | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const getter = useRef(getInventory);
  getter.current = getInventory;
  useEffect(() => {
    if (!["agents", "skills", "mcp"].includes(page)) return;
    setData(null);
    if (!sessionId || !getter.current) return;
    let active = true;
    let busy = false;
    const load = async () => {
      if (busy || document.visibilityState === "hidden" || !getter.current) return;
      busy = true;
      setLoading(true);
      try {
        const inventory = await getter.current(sessionId);
        if (active) { setData(inventory); setError(null); }
      } catch {
        if (active) setError("Unable to load integration data from this server.");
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
  }, [page, sessionId]);
  return { data, loading, error };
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
  const [showArchived, setShowArchived] = useState(false);
  const { groups: timerGroups, loading, failures } = useWorkspaceTimers(page, app.sessions, getScheduler);
  const delegations = useMemo(() => groupDelegationsBySession(Object.values(app.open)), [app.open]);
  const delegationCount = delegations.reduce((n, group) => n + group.delegations.length, 0);
  const runningCount = Object.values(app.open).filter((s) => s.busy).length;
  const filtered = app.sessions.filter((s) => (sessionFilter === "all" || s.active) &&
    `${s.title} ${s.cwd} ${s.id}`.toLowerCase().includes(search.toLowerCase()));
  const projects = projectGroups(app.sessions);
  const timerCount = timerGroups.reduce((n, group) => n + group.timers.length, 0);
  const current = app.activeId ? app.open[app.activeId] : null;
  const inventorySessionId = app.activeId ?? app.sessions.find((s) => s.active)?.id ?? null;
  const { data: inventory, loading: inventoryLoading, error: inventoryError } = useLiveInventory(page, inventorySessionId, props.getInventory);
  const inventoryHint = inventoryError ?? (!inventorySessionId ? "Open a session to view its integrations." : inventoryLoading ? "Loading live integrations…" : "No integrations found.");

  return <div className="workspace-page" data-page={page}>
    {inventory && inventory.warnings.length > 0 && <div className="workspace-warning" role="status">Partial integration data: {inventory.warnings.join("; ")}</div>}
    <header className="workspace-page-heading">
      <div><span className="workspace-overline">DRIFT WORKSPACE</span><h1>{pageTitle(page)}</h1></div>
      <button type="button" className="workspace-primary" onClick={() => onNewSession()}>+ New session</button>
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
    {page === "projects" && props.selectedProjectId ? (
      <ProjectDetailView
        project={(props.registeredProjects ?? []).find((p) => p.id === props.selectedProjectId) ?? null}
        sessions={app.sessions}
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
      const allRegistered = props.registeredProjects ?? [];
      const archivedCount = allRegistered.filter((p) => p.archived).length;
      const visibleRegistered = showArchived ? allRegistered : allRegistered.filter((p) => !p.archived);
      return <Section title="Registered projects" note={`${visibleRegistered.length || projects.length} projects`}>
      {(props.onOpenCreateProject || props.onOpenDiscoverProjects || archivedCount > 0) && (
        <div className="workspace-toolbar">
          {props.onOpenCreateProject && (
            <button type="button" className="workspace-primary" onClick={() => props.onOpenCreateProject?.()}>+ New project</button>
          )}
          {props.onOpenDiscoverProjects && (
            <button type="button" className="workspace-soft-action" onClick={() => props.onOpenDiscoverProjects?.()}>Discover historical</button>
          )}
          {archivedCount > 0 && (
            <button type="button" className="workspace-soft-action" aria-pressed={showArchived} onClick={() => setShowArchived((v) => !v)}>
              {showArchived ? "Hide archived" : `Show archived (${archivedCount})`}
            </button>
          )}
        </div>
      )}
      {visibleRegistered.length > 0 && (
        <div className="workspace-project-list">
          {visibleRegistered.map((reg) => (
            <div key={reg.id} className="workspace-project">
              <div className="workspace-project-heading">
                <strong title={reg.canonicalDir}>{reg.name}</strong>
                <span>{reg.canonicalDir}</span>
                {reg.archived && <span className="workspace-label">Archived</span>}
                {props.onSelectProject && (
                  <button type="button" className="workspace-soft-action" onClick={() => props.onSelectProject?.(reg.id)}>View details</button>
                )}
                {props.onOpenEditProject && (
                  <button type="button" className="workspace-soft-action" onClick={() => props.onOpenEditProject?.(reg)}>Edit</button>
                )}
                {props.onToggleArchiveProject && (
                  <button type="button" className="workspace-soft-action" onClick={() => props.onToggleArchiveProject?.(reg)}>
                    {reg.archived ? "Restore" : "Archive"}
                  </button>
                )}
                <button
                  type="button"
                  className="workspace-soft-action"
                  disabled={reg.archived}
                  onClick={() => props.onNewSessionWithProject ? props.onNewSessionWithProject(reg.canonicalDir, reg.id) : onNewSession(reg.canonicalDir)}
                >
                  + New session
                </button>
              </div>
              {reg.description && <p className="workspace-description">{reg.description}</p>}
            </div>
          ))}
        </div>
      )}
      {projects.length ? projects.map((project) => <div key={project.path} className="workspace-project">
        <div className="workspace-project-heading"><strong title={project.path}>{project.path}</strong><span>{project.items.length} sessions</span>
          <button type="button" className="workspace-soft-action" onClick={() => onNewSession(project.path)}>+ New session</button></div>
        <SessionRows sessions={project.items} onOpenSession={onOpenSession}/>
      </div>) : <p className="workspace-empty">Projects appear here when registered or when sessions are created within working directories.</p>}
    </Section>;
    })()}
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
    {page === "agents" && <Section title="Saved remote peers" note={inventory ? `${inventory.peers.length} peers` : "ACP"}>
      <p className="workspace-description">Saved ACP peer connections and live status from the Drift runtime. {inventory?.scope === "project" ? "Only peers attached to this session are visible in multi-user mode." : "No credentials are displayed."}</p>
      <div className="workspace-inline-metrics"><span>{delegationCount} observed delegations</span><span>{runningCount} running agent sessions</span></div>
      {inventory?.peers.map((peer) => <div className="workspace-integration-row" key={peer.agentKey}>
        <div className="workspace-integration-main"><strong>{peer.description}</strong><small>{peer.address}:{peer.port} · {peer.auth} · {peer.tls ? "TLS" : "Plaintext"}</small>
          {peer.attachedSessions.length > 0 && <small>{peer.attachedSessions.length} attached sessions</small>}</div>
        <span className={`workspace-label${peer.connected ? " workspace-connected" : ""}`}>{peer.connected ? "Connected" : "Disconnected"}</span>
      </div>)}
      {!inventory?.peers.length && <p className="workspace-empty">{inventoryHint}</p>}
      {delegations.length > 0 && <><h3 className="workspace-subheading">Loaded delegations</h3><DelegationsPanel groups={delegations}/></>}
    </Section>}
    {page === "skills" && <Section title="Discovered skills" note={inventory ? `${inventory.skills.length} available` : "Local / plugins"}>
      <p className="workspace-description">Installed skills discovered from Drift's real local and plugin search paths. Skill content is not returned over this API.</p>
      {inventory?.skills.map((skill, i) => <div className="workspace-integration-row" key={`${skill.source}/${skill.name}/${i}`}>
        <div className="workspace-integration-main"><strong>{skill.name}</strong><small>{skill.source === "local" ? "Workspace or home" : `Plugin: ${skill.source}`}</small></div>
        <span className="workspace-label">Available</span>
      </div>)}
      {!inventory?.skills.length && <p className="workspace-empty">{inventoryHint}</p>}
    </Section>}
    {page === "mcp" && <Section title="MCP servers and tools" note={inventory ? `${inventory.mcpServers.length} servers` : "MCP"}>
      <p className="workspace-description">Server configurations and connected tool names from the Drift runtime. Keys, environment variables, commands and authorization headers are never returned.</p>
      {inventory?.mcpServers.map((server) => <div className="workspace-integration-row" key={server.name}>
        <div className="workspace-integration-main"><strong>{server.name}</strong>
          <small>{server.transport} · {server.scope} · {server.toolNames.length} live tools{server.description ? ` · ${server.description}` : ""}</small>
          {server.toolNames.length > 0 && <div className="workspace-tool-tags">{server.toolNames.map((name) => <code key={name}>{name}</code>)}</div>}</div>
        <span className={`workspace-label${server.toolNames.length > 0 ? " workspace-connected" : ""}`}>{!server.enabled ? "Disabled" : server.toolNames.length > 0 ? "Tools loaded" : "Configured"}</span>
      </div>)}
      {!inventory?.mcpServers.length && <p className="workspace-empty">{inventoryHint}</p>}
    </Section>}
  </div>;
}
