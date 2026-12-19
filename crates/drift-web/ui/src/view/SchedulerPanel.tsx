import { WorkspaceDialog, PageAction } from "./WorkspaceUI";
import { useMemo, useState } from "react";
import type { ProjectRecord, ScheduledTimer } from "../acp/client";
import type { SessionSummary } from "../acp/types";

export type ScheduleKind = "one_time" | "interval" | "cron";
export type ScheduleStatus = "running" | "paused" | "cancelled" | "failed";

export interface ManagedSchedule {
  readonly id: string;
  readonly name: string;
  readonly sessionId: string;
  readonly projectId?: string | null;
  readonly targetMode: "session" | "project_new_session";
  readonly kind: ScheduleKind;
  readonly expression: string;
  readonly timezone: string;
  readonly reason: string;
  readonly status: ScheduleStatus;
  readonly nextRunAt: string | null;
  readonly lastRunAt: string | null;
  readonly lastError?: string | null;
  readonly retryCount?: number;
  readonly misfirePolicy: "skip" | "fire_once" | "catch_up";
}

export interface ScheduleExecutionRecord {
  readonly id: string;
  readonly scheduleId: string;
  readonly timestamp: string;
  readonly outcome: "succeeded" | "failed" | "skipped" | "triggered";
  readonly attempt: number;
  readonly detail?: string;
}

interface Props {
  sessions: readonly SessionSummary[];
  projects?: readonly ProjectRecord[];
  timersBySession: ReadonlyMap<string, readonly ScheduledTimer[]>;
  loading: boolean;
  failures: number;
  onOpenSession(id: string): void;
  onRefresh(): void;
  onCreateSchedule?(schedule: ManagedSchedule): Promise<void>;
  onUpdateSchedule?(schedule: ManagedSchedule, status?: ScheduleStatus): Promise<void>;
  onTriggerSchedule?(schedule: ManagedSchedule, occurrenceKey: string): Promise<void>;
}

export function validateScheduleInput(input: {
  name: string;
  kind: ScheduleKind;
  expression: string;
  timezone: string;
}): string | null {
  if (!input.name.trim()) return "Schedule name is required.";
  if (!input.timezone.trim()) return "Timezone is required.";
  try {
    Intl.DateTimeFormat(undefined, { timeZone: input.timezone.trim() });
  } catch {
    return `Invalid timezone: ${input.timezone}`;
  }
  const expr = input.expression.trim();
  if (!expr) return "Schedule expression is required.";
  if (input.kind === "interval") {
    const secs = Number(expr);
    if (!Number.isFinite(secs) || secs < 60 || secs > 86400 * 30) {
      return "Interval must be between 60 and 2592000 seconds.";
    }
  } else if (input.kind === "cron") {
    const parts = expr.split(/\s+/);
    if (parts.length < 5 || parts.length > 6) {
      return "Cron expression must have 5 or 6 fields.";
    }
  } else if (Number.isNaN(Date.parse(expr))) {
    return "One-time schedule must be a valid ISO timestamp.";
  }
  return null;
}

export function computeNextRunPreview(kind: ScheduleKind, expression: string, timezone: string, nowMs = Date.now()): string | null {
  if (validateScheduleInput({ name: "preview", kind, expression, timezone }) !== null) {
    return null;
  }
  if (kind === "one_time") {
    return new Date(Date.parse(expression.trim())).toISOString();
  }
  if (kind === "interval") {
    const secs = Number(expression.trim());
    return new Date(nowMs + secs * 1000).toISOString();
  }
  return new Date(nowMs + 3600 * 1000).toISOString();
}

export function SchedulerPanel({
  sessions,
  projects = [],
  timersBySession,
  loading,
  failures,
  onOpenSession,
  onRefresh,
  onCreateSchedule,
  onUpdateSchedule,
  onTriggerSchedule,
}: Props) {
  const initialSchedules = useMemo<ManagedSchedule[]>(() => {
    const list: ManagedSchedule[] = [];
    for (const session of sessions) {
      const timers = timersBySession.get(session.id) ?? [];
      for (const t of timers) {
        list.push({
          id: t.id,
          name: t.reason || t.id,
          sessionId: session.id,
          targetMode: "session",
          kind: t.recurring ? "interval" : "one_time",
          expression: t.intervalSeconds ? String(t.intervalSeconds) : (t.nextRunAt ?? ""),
          timezone: "UTC",
          reason: t.reason,
          status: t.status === "paused" ? "paused" : t.status === "cancelled" ? "cancelled" : "running",
          nextRunAt: t.nextRunAt,
          lastRunAt: null,
          retryCount: 0,
          misfirePolicy: "fire_once",
        });
      }
    }
    return list;
  }, [sessions, timersBySession]);

  const [overrides, setOverrides] = useState<ManagedSchedule[]>([]);
  const [customSchedules, setCustomSchedules] = useState<ManagedSchedule[]>([]);
  const [history, setHistory] = useState<ScheduleExecutionRecord[]>([]);
  const [search, setSearch] = useState("");
  const [statusFilter, setStatusFilter] = useState<"all" | ScheduleStatus>("all");
  const [editorOpen, setEditorOpen] = useState(false);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [confirmTriggerId, setConfirmTriggerId] = useState<string | null>(null);
  const [formError, setFormError] = useState<string | null>(null);

  const [name, setName] = useState("");
  const [sessionId, setSessionId] = useState(sessions[0]?.id ?? "");
  const [projectId, setProjectId] = useState(projects[0]?.id ?? "");
  const [targetMode, setTargetMode] = useState<"session" | "project_new_session">("session");
  const [kind, setKind] = useState<ScheduleKind>("interval");
  const [expression, setExpression] = useState("300");
  const [timezone, setTimezone] = useState("UTC");
  const [misfirePolicy, setMisfirePolicy] = useState<"skip" | "fire_once" | "catch_up">("fire_once");

  const schedules = useMemo(() => {
    const map = new Map<string, ManagedSchedule>();
    for (const s of initialSchedules) map.set(s.id, s);
    for (const s of customSchedules) map.set(s.id, s);
    for (const s of overrides) map.set(s.id, s);
    return Array.from(map.values());
  }, [initialSchedules, customSchedules, overrides]);

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    return schedules.filter((s) => {
      if (statusFilter !== "all" && s.status !== statusFilter) return false;
      if (!q) return true;
      return (
        s.name.toLowerCase().includes(q) ||
        s.sessionId.toLowerCase().includes(q) ||
        s.timezone.toLowerCase().includes(q) ||
        s.expression.toLowerCase().includes(q)
      );
    });
  }, [schedules, search, statusFilter]);

  const appendHistory = (scheduleId: string, outcome: ScheduleExecutionRecord["outcome"], detail?: string) => {
    setHistory((prev) => [
      {
        id: `${scheduleId}-${Date.now()}-${prev.length}`,
        scheduleId,
        timestamp: new Date().toISOString(),
        outcome,
        attempt: 1,
        detail,
      },
      ...prev.slice(0, 49),
    ]);
  };

  const openCreate = () => {
    setEditingId(null);
    setName("");
    setKind("interval");
    setExpression("300");
    setTimezone("UTC");
    setTargetMode("session");
    setMisfirePolicy("fire_once");
    setFormError(null);
    setEditorOpen(true);
  };

  const openEdit = (s: ManagedSchedule) => {
    setEditingId(s.id);
    setName(s.name);
    setSessionId(s.sessionId);
    setProjectId(s.projectId ?? "");
    setTargetMode(s.targetMode);
    setKind(s.kind);
    setExpression(s.expression);
    setTimezone(s.timezone);
    setMisfirePolicy(s.misfirePolicy);
    setFormError(null);
    setEditorOpen(true);
  };

  const saveSchedule = () => {
    const err = validateScheduleInput({ name, kind, expression, timezone });
    if (err) {
      setFormError(err);
      return;
    }
    const nextRun = computeNextRunPreview(kind, expression, timezone);
    const id = editingId ?? `sched-${Date.now()}`;
    const record: ManagedSchedule = {
      id,
      name: name.trim(),
      sessionId: sessionId || (sessions[0]?.id ?? "default"),
      projectId: targetMode === "project_new_session" ? (projectId || null) : null,
      targetMode,
      kind,
      expression: expression.trim(),
      timezone: timezone.trim(),
      reason: name.trim(),
      status: "running",
      nextRunAt: nextRun,
      lastRunAt: null,
      retryCount: 0,
      misfirePolicy,
    };
    if (editingId && onUpdateSchedule) {
      void onUpdateSchedule(record)
        .then(() => onRefresh())
        .catch((e) => setFormError(e instanceof Error ? e.message : String(e)));
    } else if (!editingId && onCreateSchedule) {
      void onCreateSchedule(record)
        .then(() => onRefresh())
        .catch((e) => setFormError(e instanceof Error ? e.message : String(e)));
    }
    setCustomSchedules((prev) => [...prev.filter((x) => x.id !== id), record]);
    setOverrides((prev) => prev.filter((x) => x.id !== id));
    setEditorOpen(false);
    setFormError(null);
  };

  const setStatus = (s: ManagedSchedule, status: ScheduleStatus) => {
    const updated: ManagedSchedule = { ...s, status, nextRunAt: status === "cancelled" ? null : s.nextRunAt };
    if (onUpdateSchedule) {
      void onUpdateSchedule(updated, status)
        .then(() => onRefresh())
        .catch((e) => setFormError(e instanceof Error ? e.message : String(e)));
    }
    setOverrides((prev) => [...prev.filter((x) => x.id !== s.id), updated]);
    appendHistory(s.id, "skipped", `Status changed to ${status}`);
  };

  const triggerNow = (s: ManagedSchedule) => {
    const nowIso = new Date().toISOString();
    const updated: ManagedSchedule = { ...s, lastRunAt: nowIso };
    if (onTriggerSchedule) {
      void onTriggerSchedule(s, nowIso)
        .then(() => onRefresh())
        .catch((e) => setFormError(e instanceof Error ? e.message : String(e)));
    }
    setOverrides((prev) => [...prev.filter((x) => x.id !== s.id), updated]);
    appendHistory(s.id, "triggered", onTriggerSchedule ? "Manual trigger requested" : "Manual trigger preview");
    setConfirmTriggerId(null);
  };

  const previewNext = computeNextRunPreview(kind, expression, timezone);

  return (
    <div className="workspace-scheduler">
      <p className="workspace-warning">Schedule edits and triggers are local previews. They do not dispatch work.</p>
      {failures > 0 && (
        <div className="workspace-warning" role="status">
          Unable to load timers for {failures} {failures === 1 ? "session" : "sessions"}. Results may be incomplete.
        </div>
      )}

      <div className="workspace-toolbar">
        <input name="scheduler-panel-search-schedules"
          type="search"
          aria-label="Search schedules"
          placeholder="Search schedules, sessions, or timezones"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
        />
        <div className="workspace-segments" role="group" aria-label="Schedule status filter">
          {(["all", "running", "paused", "cancelled", "failed"] as const).map((st) => (
            <button
              key={st}
              type="button"
              aria-pressed={statusFilter === st}
              onClick={() => setStatusFilter(st)}
            >
              {(st[0] ?? "").toUpperCase() + st.slice(1)}
            </button>
          ))}
        </div>
        <PageAction preview onClick={openCreate}>
          + New schedule
        </PageAction>
        <button type="button" className="workspace-soft-action" onClick={onRefresh}>
          Refresh
        </button>
      </div>

      {editorOpen && (
        <WorkspaceDialog onDismiss={() => setEditorOpen(false)} label={editingId ? "Edit schedule" : "Create schedule"}>
          <h3>{editingId ? "Edit schedule" : "Create schedule"}</h3>
          {formError && <div className="banner error" role="alert">{formError}</div>}
          <label>
            Name
            <input name="scheduler-panel-name" value={name} onChange={(e) => setName(e.target.value)} placeholder="Hourly health check" />
          </label>
          <label>
            Target mode
            <select name="scheduler-panel-target-mode" value={targetMode} onChange={(e) => setTargetMode(e.target.value as "session" | "project_new_session")}>
              <option value="session">Existing session</option>
              <option value="project_new_session">Project-scoped new session (preview)</option>
            </select>
          </label>
          {targetMode === "session" ? (
            <label>
              Session
              <select name="scheduler-panel-session-id" value={sessionId} onChange={(e) => setSessionId(e.target.value)}>
                {sessions.map((s) => (
                  <option key={s.id} value={s.id}>{s.title || s.id}</option>
                ))}
              </select>
            </label>
          ) : (
            <label>
              Project
              <select name="scheduler-panel-project-id" value={projectId} onChange={(e) => setProjectId(e.target.value)}>
                {projects.map((p) => (
                  <option key={p.id} value={p.id}>{p.name}</option>
                ))}
              </select>
            </label>
          )}
          <label>
            Schedule type
            <select name="scheduler-panel-kind" value={kind} onChange={(e) => setKind(e.target.value as ScheduleKind)}>
              <option value="one_time">One-time (ISO timestamp)</option>
              <option value="interval">Interval (seconds)</option>
              <option value="cron">Recurring calendar (cron)</option>
            </select>
          </label>
          <label>
            Expression
            <input name="scheduler-panel-expression" value={expression} onChange={(e) => setExpression(e.target.value)} />
          </label>
          <label>
            Timezone
            <input name="scheduler-panel-timezone" value={timezone} onChange={(e) => setTimezone(e.target.value)} />
          </label>
          <label>
            Misfire policy
            <select name="scheduler-panel-misfire-policy" value={misfirePolicy} onChange={(e) => setMisfirePolicy(e.target.value as "skip" | "fire_once" | "catch_up")}>
              <option value="fire_once">Fire once</option>
              <option value="skip">Skip missed</option>
              <option value="catch_up">Catch up</option>
            </select>
          </label>
          <div className="workspace-description">
            Next run preview: {previewNext ?? "Invalid schedule expression"}
          </div>
          <div className="workspace-toolbar">
            <button type="button" className="workspace-primary" onClick={saveSchedule}>Save schedule</button>
            <button type="button" className="workspace-soft-action" onClick={() => setEditorOpen(false)}>Cancel</button>
          </div>
        </WorkspaceDialog>
      )}

      {filtered.length === 0 ? (
        <p className="workspace-empty">
          {loading ? "Loading schedules…" : "No schedules match the current filter."}
        </p>
      ) : (
        <div className="workspace-list">
          {filtered.map((s) => (
            <div key={s.id} className="workspace-row">
              <div>
                <strong>{s.name}</strong>
                <small>
                  <span className="workspace-label">{s.status}</span> · Target:{" "}
                  {s.targetMode === "project_new_session"
                    ? (projects.find((p) => p.id === s.projectId)?.name ?? s.projectId ?? "Project")
                    : (sessions.find((x) => x.id === s.sessionId)?.title || s.sessionId)} ·{" "}
                  {s.kind} ({s.expression})
                </small>
                <small>
                  Next run: {s.nextRunAt ?? "—"} ({s.timezone}) · Last run: {s.lastRunAt ?? "—"} · Retries: {s.retryCount ?? 0}
                </small>
              </div>
              <div className="workspace-toolbar">
                {s.targetMode === "session" && (
                  <button type="button" className="workspace-soft-action" onClick={() => onOpenSession(s.sessionId)}>
                    Open session
                  </button>
                )}
                <button type="button" className="workspace-soft-action" onClick={() => openEdit(s)}>
                  Edit
                </button>
                {s.status === "running" ? (
                  <button type="button" className="workspace-soft-action" onClick={() => setStatus(s, "paused")}>
                    Pause
                  </button>
                ) : s.status === "paused" ? (
                  <button type="button" className="workspace-soft-action" onClick={() => setStatus(s, "running")}>
                    Resume
                  </button>
                ) : null}
                {s.status !== "cancelled" && (
                  <button type="button" className="workspace-soft-action" onClick={() => setStatus(s, "cancelled")}>
                    Cancel
                  </button>
                )}
                {confirmTriggerId === s.id ? (
                  <>
                    <button type="button" className="workspace-primary" onClick={() => triggerNow(s)}>
                      Confirm trigger
                    </button>
                    <button type="button" className="workspace-soft-action" onClick={() => setConfirmTriggerId(null)}>
                      Keep
                    </button>
                  </>
                ) : (
                  <button type="button" className="workspace-soft-action" onClick={() => setConfirmTriggerId(s.id)}>
                    Trigger now
                  </button>
                )}
              </div>
            </div>
          ))}
        </div>
      )}

      <div className="workspace-section-sub">
        {history.length === 0 ? (
          <details className="workspace-disclosure">
            <summary>Execution history (0) · Local preview</summary>
            <p className="workspace-empty">
              No executions recorded yet. Create a schedule preview above or use Trigger now on a running timer to see execution events here.
            </p>
          </details>
        ) : (
          <>
            <h4>Execution history ({history.length}) · Local preview</h4>
            <ul className="workspace-history">
              {history.map((h) => (
                <li key={h.id}>
                  <span>{h.timestamp}</span> — <strong>{h.outcome}</strong> (attempt {h.attempt})
                  {h.detail ? `: ${h.detail}` : ""}
                </li>
              ))}
            </ul>
          </>
        )}
      </div>
    </div>
  );
}
