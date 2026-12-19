import { Notice, PageAction } from "./WorkspaceUI";
import { useMemo, useRef, useState } from "react";
import type { ProjectRecord, ProviderListResult, WorkspaceInventory } from "../acp/client";
import type { SessionSummary } from "../acp/types";
import type { SessionDelegationGroup } from "../diff/session-tables";

export interface OverviewMetrics {
  readonly projectsCount: number;
  readonly archivedProjectsCount: number;
  readonly discoveredFoldersCount: number;
  readonly activeSessionsCount: number;
  readonly pendingApprovalsCount: number;
  readonly scheduledTimersCount: number;
  readonly delegationsCount: number;
  readonly providerCount: number | null;
  readonly mcpCount: number | null;
  readonly recordedCostUsd: number | null;
  readonly stale: boolean;
  readonly partialFailure: boolean;
}

export function computeOverviewMetrics(input: {
  registeredProjects: readonly ProjectRecord[];
  sessionGroupsCount: number;
  sessions: readonly SessionSummary[];
  pendingApprovalsCount: number;
  scheduledTimersCount: number;
  delegations: readonly SessionDelegationGroup[];
  providers: ProviderListResult | null;
  inventory: WorkspaceInventory | null;
  timerFailures: number;
  lastRefreshMs: number | null;
  nowMs: number;
  staleThresholdMs?: number;
}): OverviewMetrics {
  const activeRegistered = input.registeredProjects.filter((p) => !p.archived).length;
  const archivedProjectsCount = input.registeredProjects.filter((p) => p.archived).length;
  const discoveredFoldersCount = input.sessionGroupsCount;
  // Never substitute discovered folder counts for an empty project registry.
  const projectsCount = activeRegistered;
  const activeSessionsCount = input.sessions.filter((s) => s.active).length;
  const delegationsCount = input.delegations.reduce((n, g) => n + g.delegations.length, 0);

  const providers = input.providers?.providers ?? [];
  const mcpCount = input.inventory?.mcpServers.length ?? 0;

  const threshold = input.staleThresholdMs ?? 120_000;
  const stale = input.lastRefreshMs === null ? true : input.nowMs - input.lastRefreshMs > threshold;
  const partialFailure = input.timerFailures > 0 || input.providers === null || (input.sessions.length > 0 && input.inventory === null);

  return {
    projectsCount,
    archivedProjectsCount,
    discoveredFoldersCount,
    activeSessionsCount,
    pendingApprovalsCount: input.pendingApprovalsCount,
    scheduledTimersCount: input.scheduledTimersCount,
    delegationsCount,
    providerCount: input.providers ? providers.length : null,
    mcpCount: input.inventory ? mcpCount : null,
    recordedCostUsd: null,
    stale,
    partialFailure,
  };
}

interface Props {
  sessions: readonly SessionSummary[];
  registeredProjects: readonly ProjectRecord[];
  sessionGroups: readonly { path: string; items: readonly SessionSummary[] }[];
  delegations: readonly SessionDelegationGroup[];
  providers: ProviderListResult | null;
  inventory: WorkspaceInventory | null;
  pendingApprovalsCount: number;
  scheduledTimersCount: number;
  timerFailures: number;
  onNavigate(page: "overview" | "sessions" | "projects" | "providers" | "settings" | "agents" | "skills" | "mcp" | "scheduler" | "delegations"): void;
  onOpenSession(id: string): void;
  refreshSummary?(): Promise<void>;
  onNewSession(folder?: string): void;
}

export function OverviewPanel({
  sessions,
  registeredProjects,
  sessionGroups,
  delegations,
  providers,
  inventory,
  pendingApprovalsCount,
  scheduledTimersCount,
  timerFailures,
  onNavigate,
  onOpenSession,
  onNewSession,
  refreshSummary,
}: Props) {
  const [lastRefreshMs, setLastRefreshMs] = useState<number | null>(() => Date.now());
  const [refreshing, setRefreshing] = useState(false);

  const metrics = useMemo(
    () =>
      computeOverviewMetrics({
        registeredProjects,
        sessionGroupsCount: sessionGroups.length,
        sessions,
        pendingApprovalsCount,
        scheduledTimersCount,
        delegations,
        providers,
        inventory,
        timerFailures,
        lastRefreshMs,
        nowMs: Date.now(),
      }),
    [
      registeredProjects,
      sessionGroups.length,
      sessions,
      pendingApprovalsCount,
      scheduledTimersCount,
      delegations,
      providers,
      inventory,
      timerFailures,
      lastRefreshMs,
    ],
  );

  const [failed, setFailed] = useState(false);
  const refreshSeqRef = useRef(0);
  const triggerRefresh = async () => {
    if (!refreshSummary || refreshing) return;
    const seq = ++refreshSeqRef.current;
    setRefreshing(true);
    setFailed(false);
    try {
      await refreshSummary();
      if (refreshSeqRef.current === seq) {
        setLastRefreshMs(Date.now());
      }
    } catch {
      if (refreshSeqRef.current === seq) {
        setFailed(true);
      }
    } finally {
      if (refreshSeqRef.current === seq) {
        setRefreshing(false);
      }
    }
  };

  return (
    <div className="workspace-overview">
      <PageAction busy={refreshing} disabled={!refreshSummary} onClick={triggerRefresh}>
        {refreshing ? "Refreshing…" : "Refresh summary"}
      </PageAction>
      {failed && <Notice>Unable to refresh sessions. Try again.</Notice>}
      <div className="workspace-toolbar">
        <span className="workspace-description">
          Last refresh: {lastRefreshMs ? new Date(lastRefreshMs).toLocaleTimeString() : "never"}
        </span>
        {metrics.stale && <span className="workspace-label">Stale</span>}
        {metrics.partialFailure && (
          <div className="workspace-warning" role="status">
            Partial telemetry: some subsystem data is unavailable; available counts are preserved.
          </div>
        )}
      </div>

      <div className="workspace-grid" role="region" aria-label="Workspace metrics">
        <div className="workspace-card">
          <h3>Projects</h3>
          <strong>{metrics.projectsCount}</strong>
          <span className="workspace-description">
            {metrics.archivedProjectsCount} archived · {metrics.discoveredFoldersCount} discovered
          </span>
          <div className="ws-card-actions">
            <button type="button" className="workspace-soft-action" onClick={() => onNavigate("projects")}>
              View projects
            </button>
          </div>
        </div>
        <div className="workspace-card">
          <h3>Active sessions</h3>
          <strong>{metrics.activeSessionsCount}</strong>
          <div className="ws-card-actions">
            <button type="button" className="workspace-soft-action" onClick={() => onNavigate("sessions")}>
              View sessions
            </button>
          </div>
        </div>
        <div className="workspace-card">
          <h3>Pending approvals</h3>
          <strong>{metrics.pendingApprovalsCount}</strong>
          <div className="ws-card-actions">
            <button type="button" className="workspace-soft-action" onClick={() => onNavigate("sessions")}>
              Inspect approvals
            </button>
          </div>
        </div>
        <div className="workspace-card">
          <h3>Scheduled work</h3>
          <strong>{metrics.scheduledTimersCount}</strong>
          <div className="ws-card-actions">
            <button type="button" className="workspace-soft-action" onClick={() => onNavigate("scheduler")}>
              View scheduler
            </button>
          </div>
        </div>
        <div className="workspace-card">
          <h3>Delegations</h3>
          <strong>{metrics.delegationsCount}</strong>
          <div className="ws-card-actions">
            <button type="button" className="workspace-soft-action" onClick={() => onNavigate("delegations")}>
              View delegations
            </button>
          </div>
        </div>
        <div className="workspace-card">
          <h3>Integrations</h3>
          <strong>{metrics.providerCount !== null && metrics.mcpCount !== null ? metrics.providerCount + metrics.mcpCount : "—"}</strong>
          <div className="ws-card-actions">
            <button type="button" className="workspace-soft-action" onClick={() => onNavigate("providers")}>
              Providers · {metrics.providerCount ?? "Unavailable"}
            </button>
            <button type="button" className="workspace-soft-action" onClick={() => onNavigate("mcp")}>
              MCP servers · {metrics.mcpCount ?? "Unavailable"}
            </button>
          </div>
        </div>
      </div>

      <section className="workspace-section" aria-label="Token and cost telemetry">
        <h3>Usage &amp; cost telemetry</h3>
        <p className="workspace-description">
          {metrics.recordedCostUsd === null
            ? "Cost and token totals are unavailable (no authoritative billing ledger recorded for this owner; not estimated)."
            : `$${metrics.recordedCostUsd.toFixed(2)} recorded`}
        </p>
      </section>

      <section className="workspace-section" aria-label="Recent activity">
        <h3>Recent activity</h3>
        {sessions.length === 0 ? (
          <div className="workspace-empty">
            <p>No sessions recorded yet.</p>
            <button type="button" className="workspace-primary" onClick={() => onNewSession()}>
              Create first session
            </button>
          </div>
        ) : (
          <div className="workspace-list">
            {sessions.slice(0, 6).map((s) => (
              <div className="workspace-compact-row" key={s.id}>
                <button type="button" onClick={() => onOpenSession(s.id)}>
                  {s.title}
                </button>
                <span>{s.active ? "active" : "historical"}</span>
              </div>
            ))}
          </div>
        )}
      </section>
    </div>
  );
}
