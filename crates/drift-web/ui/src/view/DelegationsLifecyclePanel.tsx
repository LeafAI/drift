import { RowActions, WorkspaceDialog } from "./WorkspaceUI";
import { useMemo, useState } from "react";
import type { SessionDelegationGroup } from "../diff/session-tables";

export type DelegationStatus = "queued" | "running" | "completed" | "failed" | "cancelled" | "unknown";

export interface DelegationRecord {
  readonly id: string;
  readonly attempt: number;
  readonly parentSessionId: string;
  readonly parentSessionTitle: string;
  readonly targetSessionId: string;
  readonly project: string;
  readonly prompt: string;
  readonly status: DelegationStatus;
  readonly timestamp: string;
  readonly resultSummary?: string;
}

export function normalizeDelegationStatus(raw?: string): DelegationStatus {
  switch ((raw ?? "").toLowerCase()) {
    case "queued":
    case "pending":
      return "queued";
    case "running":
    case "in_progress":
      return "running";
    case "completed":
    case "done":
    case "ok":
      return "completed";
    case "failed":
    case "error":
      return "failed";
    case "cancelled":
    case "canceled":
    case "aborted":
      return "cancelled";
    default:
      return "unknown";
  }
}

export function redactDelegationPayload(raw: string): string {
  return raw
    .replace(/(bearer\s+)[a-zA-Z0-9._-]+/gi, "$1[REDACTED]")
    .replace(/(api[_-]?key|token|secret|password)=[^\s&]+/gi, "$1=[REDACTED]");
}

export function buildRetryAttempt(prev: DelegationRecord): DelegationRecord {
  return {
    ...prev,
    id: `${prev.id}-retry-${prev.attempt + 1}`,
    attempt: prev.attempt + 1,
    status: "queued",
    timestamp: new Date().toISOString(),
    resultSummary: `Linked retry attempt #${prev.attempt + 1} from ${prev.id}`,
  };
}

interface Props {
  groups: readonly SessionDelegationGroup[];
  onOpenSession(id: string): void;
  onCreateDelegation?(record: DelegationRecord): Promise<void>;
  onTransitionDelegation?(id: string, nextStatus: DelegationStatus, note: string): Promise<void>;
  onRetryDelegation?(prev: DelegationRecord, attempt: DelegationRecord): Promise<void>;
}

export function DelegationsLifecyclePanel({
  groups,
  onOpenSession,
  onCreateDelegation,
  onTransitionDelegation,
  onRetryDelegation,
}: Props) {
  const initialRecords = useMemo<DelegationRecord[]>(() => {
    const out: DelegationRecord[] = [];
    for (const g of groups) {
      for (const item of g.delegations) {
        const rec = item as unknown as Record<string, unknown>;
        const id = String(rec.id ?? rec.callId ?? `${g.sessionId}-${out.length + 1}`);
        const status = normalizeDelegationStatus(String(rec.status ?? rec.state ?? "unknown"));
        out.push({
          id,
          attempt: 1,
          parentSessionId: g.sessionId,
          parentSessionTitle: g.sessionTitle,
          targetSessionId: String(rec.targetSessionId ?? rec.subSessionId ?? g.sessionId),
          project: String(rec.cwd ?? g.sessionTitle),
          prompt: redactDelegationPayload(String(rec.prompt ?? rec.title ?? rec.name ?? "Delegated call")),
          status,
          timestamp: String(rec.timestamp ?? ""),
          resultSummary: rec.summary ? redactDelegationPayload(String(rec.summary)) : undefined,
        });
      }
    }
    return out.slice(0, 200);
  }, [groups]);

  const [records, setRecords] = useState<DelegationRecord[]>([]);
  const [initialized, setInitialized] = useState(false);
  const effective = initialized ? records : initialRecords;

  const [statusFilter, setStatusFilter] = useState<"all" | DelegationStatus>("running");
  const [query, setQuery] = useState("");
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [confirmRetryId, setConfirmRetryId] = useState<string | null>(null);
  const [createOpen, setCreateOpen] = useState(false);
  const [newParentId, setNewParentId] = useState(groups[0]?.sessionId ?? "");
  const [newTargetId, setNewTargetId] = useState("");
  const [newPrompt, setNewPrompt] = useState("");
  const [auditLog, setAuditLog] = useState<string[]>([]);

  const ensureInit = (): DelegationRecord[] => {
    if (initialized) return records;
    setRecords(initialRecords);
    setInitialized(true);
    return initialRecords;
  };

  const recordAudit = (msg: string) => {
    setAuditLog((prev) => [`${new Date().toISOString()} ${redactDelegationPayload(msg)}`, ...prev.slice(0, 29)]);
  };

  const transitionStatus = (id: string, nextStatus: DelegationStatus, note: string) => {
    if (onTransitionDelegation) {
      void onTransitionDelegation(id, nextStatus, note)
        .then(() => recordAudit(`delegation.synced id=${id} status=${nextStatus}`))
        .catch((e) =>
          recordAudit(`delegation.error id=${id} err=${e instanceof Error ? e.message : String(e)}`),
        );
    }
    const current = ensureInit();
    setRecords(current.map((r) => (r.id === id ? { ...r, status: nextStatus, resultSummary: note } : r)));
    recordAudit(`delegation.${nextStatus} id=${id}`);
  };

  const retryDelegation = (rec: DelegationRecord) => {
    const current = ensureInit();
    const attempt = buildRetryAttempt(rec);
    if (onRetryDelegation) {
      void onRetryDelegation(rec, attempt)
        .then(() => recordAudit(`delegation.retry_synced parent=${rec.id} attempt=${attempt.attempt}`))
        .catch((e) =>
          recordAudit(`delegation.retry_error id=${rec.id} err=${e instanceof Error ? e.message : String(e)}`),
        );
    }
    setRecords([attempt, ...current]);
    setConfirmRetryId(null);
    recordAudit(`delegation.retry parent=${rec.id} attempt=${attempt.attempt}`);
  };

  const createDelegation = () => {
    if (!newPrompt.trim()) return;
    const current = ensureInit();
    const parentId = newParentId || groups[0]?.sessionId || "session-unknown";
    const parentTitle = groups.find((g) => g.sessionId === parentId)?.sessionTitle ?? parentId;
    const id = `del-${Date.now().toString(36)}`;
    const rec: DelegationRecord = {
      id,
      attempt: 1,
      parentSessionId: parentId,
      parentSessionTitle: parentTitle,
      targetSessionId: newTargetId.trim() || `${parentId}-sub`,
      project: parentTitle,
      prompt: redactDelegationPayload(newPrompt.trim()),
      status: "queued",
      timestamp: new Date().toISOString(),
    };
    if (onCreateDelegation) {
      void onCreateDelegation(rec)
        .then(() => recordAudit(`delegation.create_synced id=${id}`))
        .catch((e) =>
          recordAudit(`delegation.create_error id=${id} err=${e instanceof Error ? e.message : String(e)}`),
        );
    }
    setRecords([rec, ...current]);
    setNewPrompt("");
    setCreateOpen(false);
    recordAudit(`delegation.created id=${id} parent=${parentId}`);
  };

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    return effective.filter((r) => {
      if (statusFilter !== "all" && r.status !== statusFilter) return false;
      if (!q) return true;
      return (
        r.id.toLowerCase().includes(q) ||
        r.prompt.toLowerCase().includes(q) ||
        r.parentSessionTitle.toLowerCase().includes(q) ||
        r.targetSessionId.toLowerCase().includes(q)
      );
    });
  }, [effective, statusFilter, query]);

  const selected = useMemo(() => effective.find((r) => r.id === selectedId) ?? null, [effective, selectedId]);

  return (
    <div className="workspace-delegations-view">
      <p className="workspace-description">
        Queue, cancel and retry are previews only. They do not change running tasks.
      </p>

      <div className="workspace-toolbar">
        <input name="delegations-lifecycle-panel-search-delegations"
          type="search"
          aria-label="Search delegations"
          placeholder="Search ID, prompt, or session"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
        />
        <select name="delegations-lifecycle-panel-filter-delegation-status"
          aria-label="Filter delegation status"
          value={statusFilter}
          onChange={(e) => setStatusFilter(e.target.value as "all" | DelegationStatus)}
        >
          <option value="all">All statuses</option>
          <option value="queued">Queued</option>
          <option value="running">Running</option>
          <option value="completed">Completed</option>
          <option value="failed">Failed</option>
          <option value="cancelled">Cancelled</option>
          <option value="unknown">Unknown</option>
        </select>
        <span className="workspace-description">Dispatch is preview-only; use Scan saved sessions to inspect recorded delegations.</span>
      </div>

      {createOpen && (
        <WorkspaceDialog onDismiss={() => setCreateOpen(false)} label="Create delegation">
          <h3>Create delegation</h3>
          <label>
            Parent session
            <select name="delegations-lifecycle-panel-new-parent-id" value={newParentId} onChange={(e) => setNewParentId(e.target.value)}>
              {groups.map((g) => (
                <option key={g.sessionId} value={g.sessionId}>{g.sessionTitle}</option>
              ))}
            </select>
          </label>
          <label>
            Target sub-session ID (optional)
            <input name="delegations-lifecycle-panel-new-target-id" value={newTargetId} onChange={(e) => setNewTargetId(e.target.value)} />
          </label>
          <label>
            Prompt
            <input name="delegations-lifecycle-panel-new-prompt" value={newPrompt} onChange={(e) => setNewPrompt(e.target.value)} />
          </label>
          <div className="workspace-toolbar">
            <button type="button" className="workspace-primary" onClick={createDelegation}>Queue delegation</button>
            <button type="button" className="workspace-soft-action" onClick={() => setCreateOpen(false)}>Cancel</button>
          </div>
        </WorkspaceDialog>
      )}

      {filtered.length === 0 ? (
        <p className="workspace-empty">
          {statusFilter === "running" && !query.trim() ? "No running delegations." : "No delegations match the current filter."}
          {effective.length > 0 && " Choose All statuses to see all " + effective.length + "."}
        </p>
      ) : (
        <div className="workspace-list">
          {filtered.map((rec) => (
            <div className="workspace-integration-row" key={`${rec.id}:${rec.attempt}`}>
              <div>
                <strong>{rec.prompt}</strong>
                <small>
                  {rec.id} · attempt #{rec.attempt} · status={rec.status} · parent={rec.parentSessionTitle} ·
                  target={rec.targetSessionId}
                </small>
                {rec.resultSummary && <small>{rec.resultSummary}</small>}
              </div>
              <div className="workspace-toolbar">
                <button type="button" className="workspace-soft-action" onClick={() => setSelectedId(rec.id)}>
                  Inspect
                </button>
                <RowActions label={`Actions for delegation ${rec.id}`}>
                  <button type="button" className="workspace-soft-action" onClick={() => onOpenSession(rec.parentSessionId)}>
                    Open parent session
                  </button>
                  <button type="button" className="workspace-soft-action" onClick={() => onOpenSession(rec.targetSessionId)}>
                    Open target session
                  </button>
                  {rec.status === "queued" && (
                    <button
                      type="button"
                      className="workspace-soft-action"
                      onClick={() => transitionStatus(rec.id, "cancelled", "Cancelled while queued")}
                    >
                      Cancel queued
                    </button>
                  )}
                  {rec.status === "running" && (
                    <button
                      type="button"
                      className="workspace-soft-action danger"
                      onClick={() => transitionStatus(rec.id, "cancelled", "Abort requested for running task")}
                    >
                      Request abort
                    </button>
                  )}
                  {rec.status === "failed" && (
                    confirmRetryId === rec.id ? (
                      <button
                        type="button"
                        className="workspace-primary"
                        onClick={() => retryDelegation(rec)}
                      >
                        Confirm retry
                      </button>
                    ) : (
                      <button
                        type="button"
                        className="workspace-soft-action"
                        onClick={() => setConfirmRetryId(rec.id)}
                      >
                        Retry
                      </button>
                    )
                  )}
                </RowActions>
              </div>
            </div>
          ))}
        </div>
      )}

      {selected && (
        <div className="workspace-card" aria-label="Delegation detail">
          <h3>Delegation detail: {selected.id}</h3>
          <p className="workspace-description">
            Attempt #{selected.attempt} · Status: {selected.status} · Project: {selected.project}
          </p>
          <p className="workspace-description">Prompt: {selected.prompt}</p>
          {selected.resultSummary && <p className="workspace-description">Result: {selected.resultSummary}</p>}
        </div>
      )}

      {auditLog.length > 0 && (
        <div className="workspace-section-sub">
          <h4>Redacted delegation audit log</h4>
          <ul className="workspace-history">
            {auditLog.map((entry, idx) => (
              <li key={idx}>{entry}</li>
            ))}
          </ul>
        </div>
      )}
    </div>
  );
}
