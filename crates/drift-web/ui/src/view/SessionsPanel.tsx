import { Field, RowActions, Segments, Select, Toolbar } from "./WorkspaceUI";
import { copyTextToClipboard } from "../lib/copy";
import { useEffect, useMemo, useState } from "react";
import type { SessionSummary } from "../acp/types";

export type SessionSortKey = "recent" | "title" | "status";

export interface SessionLifecycleState {
  readonly archivedIds: readonly string[];
  readonly customTitles: Readonly<Record<string, string>>;
  readonly providerOverrides: Readonly<Record<string, string>>;
  readonly tags: Readonly<Record<string, string>>;
}

export interface BulkOutcome {
  readonly id: string;
  readonly ok: boolean;
  readonly reason?: string;
}

export function filterAndSortSessions(
  sessions: readonly SessionSummary[],
  opts: {
    query: string;
    status: "all" | "active" | "archived";
    projectFilter: string;
    sortKey: SessionSortKey;
    archivedIds: ReadonlySet<string>;
    customTitles: Readonly<Record<string, string>>;
  },
): SessionSummary[] {
  const q = opts.query.trim().toLowerCase();
  const filtered = sessions.filter((s) => {
    const isArchived = opts.archivedIds.has(s.id);
    if (opts.status === "active" && isArchived) return false;
    if (opts.status === "archived" && !isArchived) return false;
    if (opts.projectFilter !== "all" && (s.cwd ?? "") !== opts.projectFilter) return false;
    if (!q) return true;
    const title = (opts.customTitles[s.id] ?? s.title ?? "").toLowerCase();
    return (
      title.includes(q) ||
      s.id.toLowerCase().includes(q) ||
      (s.cwd ?? "").toLowerCase().includes(q)
    );
  });

  const sorted = [...filtered];
  void opts.archivedIds;
  if (opts.sortKey === "title") {
    sorted.sort((a, b) =>
      (opts.customTitles[a.id] ?? a.title).localeCompare(opts.customTitles[b.id] ?? b.title),
    );
  } else if (opts.sortKey === "status") {
    sorted.sort((a, b) => Number(b.active) - Number(a.active));
  } else {
    sorted.sort((a, b) => Date.parse(b.updatedAt) - Date.parse(a.updatedAt));
  }
  return sorted;
}

export function applyBulkArchive(
  ids: readonly string[],
  authorizedIds: ReadonlySet<string>,
  targetArchived: boolean,
  currentArchived: ReadonlySet<string>,
): { nextArchived: Set<string>; outcomes: BulkOutcome[] } {
  const next = new Set(currentArchived);
  const outcomes: BulkOutcome[] = [];
  for (const id of ids) {
    if (!authorizedIds.has(id)) {
      outcomes.push({ id, ok: false, reason: "Unauthorized or owned by another user." });
      continue;
    }
    if (targetArchived) next.add(id);
    else next.delete(id);
    outcomes.push({ id, ok: true });
  }
  return { nextArchived: next, outcomes };
}

interface Props {
  sessions: readonly SessionSummary[];
  activeId: string | null;
  onOpenSession(id: string): void;
  onNewSession(folder?: string): void;
  onDeleteSession(id: string): void;
}

export function SessionsPanel({
  sessions,
  activeId,
  onOpenSession,
  onNewSession,
  onDeleteSession,
}: Props) {
  const [copyResult, setCopyResult] = useState<{ id: string; ok: boolean } | null>(null);
  useEffect(() => {
    if (!copyResult?.ok) return;
    const timer = setTimeout(() => setCopyResult(null), 2000);
    return () => clearTimeout(timer);
  }, [copyResult]);

  const [query, setQuery] = useState("");
  const [statusFilter, setStatusFilter] = useState<"all" | "active" | "archived">("all");
  const [projectFilter, setProjectFilter] = useState("all");
  const [sortKey, setSortKey] = useState<SessionSortKey>("recent");
  const [page, setPage] = useState(1);
  const pageSize = 8;

  const [archivedIds, setArchivedIds] = useState<Set<string>>(new Set());
  const [customTitles, setCustomTitles] = useState<Record<string, string>>({});
  const [providerOverrides, setProviderOverrides] = useState<Record<string, string>>({});
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const [renamingId, setRenamingId] = useState<string | null>(null);
  const [renameDraft, setRenameDraft] = useState("");
  const [bulkOutcomes, setBulkOutcomes] = useState<BulkOutcome[]>([]);
  const [confirmBulkArchive, setConfirmBulkArchive] = useState(false);

  const projectOptions = useMemo(() => {
    const set = new Set<string>();
    for (const s of sessions) {
      if (s.cwd) set.add(s.cwd);
    }
    return Array.from(set).sort();
  }, [sessions]);

  const labels = useMemo(() => {
    const counts = new Map<string, number>();
    return new Map(projectOptions.map(path => {
      const leaf = path.split(/[\\/]/).filter(Boolean).pop() || "Root";
      const n = (counts.get(leaf) ?? 0) + 1;
      counts.set(leaf, n);
      return [path, n === 1 ? leaf : leaf + " (" + n + ")"] as const;
    }));
  }, [projectOptions]);

  const authorizedIds = useMemo(() => new Set(sessions.map((s) => s.id)), [sessions]);

  const filtered = useMemo(
    () =>
      filterAndSortSessions(sessions, {
        query,
        status: statusFilter,
        projectFilter,
        sortKey,
        archivedIds,
        customTitles,
      }),
    [sessions, query, statusFilter, projectFilter, sortKey, archivedIds, customTitles],
  );

  const totalPages = Math.max(1, Math.ceil(filtered.length / pageSize));
  const currentPage = Math.min(page, totalPages);
  const pageRows = filtered.slice((currentPage - 1) * pageSize, currentPage * pageSize);

  const toggleSelect = (id: string) => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const commitRename = (id: string) => {
    const trimmed = renameDraft.trim();
    if (trimmed) {
      setCustomTitles((prev) => ({ ...prev, [id]: trimmed }));
    }
    setRenamingId(null);
  };

  const runBulk = (targetArchived: boolean) => {
    const res = applyBulkArchive(
      Array.from(selectedIds),
      authorizedIds,
      targetArchived,
      archivedIds,
    );
    setArchivedIds(res.nextArchived);
    setBulkOutcomes(res.outcomes);
    setConfirmBulkArchive(false);
    setSelectedIds(new Set());
  };

  return (
    <div className="workspace-sessions">
      <p className="workspace-warning">Rename, archive and model override previews last only while this panel is open.</p>
      <Toolbar>
        <Field name="sessions-panel-search-sessions"
          type="search"
          label="Search sessions"
          placeholder="Search title, ID, or project path"
          value={query}
          onChange={(e) => { setQuery(e.target.value); setPage(1); }}
        />
        <Segments label="Session status filter">
          {(["all", "active", "archived"] as const).map((st) => (
            <button
              key={st}
              type="button"
              aria-pressed={statusFilter === st}
              onClick={() => { setStatusFilter(st); setPage(1); }}
            >
              {(st[0] ?? "").toUpperCase() + st.slice(1)}
            </button>
          ))}
        </Segments>
        <Select name="sessions-panel-filter-by-project"
          label="Filter by project"
          value={projectFilter}
          onChange={(e) => { setProjectFilter(e.target.value); setPage(1); }}
        >
          <option value="all">All projects</option>
          {projectOptions.map((cwd) => (
            <option key={cwd} value={cwd}>{labels.get(cwd)}</option>
          ))}
        </Select>
        <Select name="sessions-panel-sort-sessions"
          label="Sort sessions"
          value={sortKey}
          onChange={(e) => setSortKey(e.target.value as SessionSortKey)}
        >
          <option value="recent">Recent activity</option>
          <option value="title">Title</option>
          <option value="status">Runtime status</option>
        </Select>
      </Toolbar>

      {selectedIds.size > 0 && (
        <div className="workspace-toolbar" role="region" aria-label="Bulk session actions">
          <span>{selectedIds.size} selected</span>
          {!confirmBulkArchive ? (
            <button type="button" className="workspace-soft-action" onClick={() => setConfirmBulkArchive(true)}>
              Archive selected
            </button>
          ) : (
            <button type="button" className="workspace-primary" onClick={() => runBulk(true)}>
              Confirm bulk archive
            </button>
          )}
          <button type="button" className="workspace-soft-action" onClick={() => runBulk(false)}>
            Restore selected
          </button>
        </div>
      )}

      {bulkOutcomes.length > 0 && (
        <ul className="workspace-history">
          {bulkOutcomes.map((o) => (
            <li key={o.id}>
              {o.id}: {o.ok ? "ok" : `failed (${o.reason ?? "denied"})`}
            </li>
          ))}
        </ul>
      )}

      {pageRows.length === 0 ? (
        <p className="workspace-empty">No matching sessions. Create a new session to get started.</p>
      ) : (
        <div className="workspace-list">
          {pageRows.map((s) => {
            if (!s) return null;
            const isArchived = archivedIds.has(s.id);
            const title = customTitles[s.id] ?? s.title;
            const overrideModel = providerOverrides[s.id];
            return (
              <div className="workspace-session-row" key={s.id}>
                <label className="workspace-session-check">
                  <input name="sessions-panel-selected-ids-has"
                    type="checkbox"
                    checked={selectedIds.has(s.id)}
                    onChange={() => toggleSelect(s.id)}
                    aria-label={`Select ${title}`}
                  />
                </label>
                <div className="workspace-session-meta">
                  {renamingId === s.id ? (
                    <span className="workspace-toolbar">
                      <input autoFocus name="sessions-panel-rename-session"
                        aria-label="Rename session"
                        value={renameDraft}
                        onChange={(e) => setRenameDraft(e.target.value)}
                      />
                      <button type="button" className="workspace-primary" onClick={() => commitRename(s.id)}>
                        Save
                      </button>
                      <button type="button" className="workspace-soft-action" onClick={() => setRenamingId(null)}>
                        Cancel
                      </button>
                    </span>
                  ) : (
                    <button type="button" className="workspace-session-open" onClick={() => onOpenSession(s ? s.id : "")}>
                      <strong>{title}</strong>
                      <small title={s.cwd ?? undefined}>
                        {s.active ? "runtime active" : "historical"} ·{" "}
                        {isArchived ? "archived" : "visible"} ·{" "}
                        {s.cwd ?? "missing project dir (read-only history)"}
                        {overrideModel ? ` · model override: ${overrideModel}` : ""}
                      </small>
                    </button>
                  )}
                  {copyResult?.id === s.id && (copyResult.ok ? (
                    <span className="workspace-label" role="status">Session ID copied</span>
                  ) : (
                    <div role="status">
                      Copy unavailable. Select the session ID manually.
                      <input readOnly aria-label="Session ID" name="session-id" value={s.id} onFocus={e => e.currentTarget.select()} />
                    </div>
                  ))}
                  {activeId === s.id && <span className="workspace-label">Selected</span>}
                </div>
                <div className="workspace-session-actions">
                  <button type="button" className="workspace-soft-action" onClick={() => onOpenSession(s ? s.id : "")}>
                    Resume
                  </button>
                  <RowActions label={`Actions for ${title}`}>
                    <button
                      type="button"
                      className="workspace-soft-action"
                      onClick={async () => {
                        const ok = await copyTextToClipboard(s.id);
                        setCopyResult({ id: s.id, ok });
                      }}
                    >
                      Copy session ID
                    </button>
                    <button
                      type="button"
                      className="workspace-soft-action"
                      onClick={() => { setRenamingId(s.id); setRenameDraft(title); }}
                    >
                      Rename
                    </button>
                    <button
                      type="button"
                      className="workspace-soft-action"
                      onClick={() =>
                        setArchivedIds((prev) => {
                          const next = new Set(prev);
                          if (next.has(s.id)) next.delete(s.id);
                          else next.add(s.id);
                          return next;
                        })
                      }
                    >
                      {isArchived ? "Restore" : "Archive"}
                    </button>
                    <button
                      type="button"
                      className="workspace-soft-action"
                      onClick={() =>
                        setProviderOverrides((prev) => ({
                          ...prev,
                          [s.id]: prev[s.id] ? "" : "override-next-turn",
                        }))
                      }
                    >
                      {overrideModel ? "Clear override" : "Model override"}
                    </button>
                    <div className="ws-actions-divider" role="separator" />
                    <button
                      type="button"
                      className="workspace-soft-action danger"
                      aria-label={`Delete ${title}`}
                      onClick={() => {
                        if (confirm(`Delete ${title}? This cannot be undone.`)) onDeleteSession(s.id);
                      }}
                    >
                      Delete
                    </button>
                  </RowActions>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {totalPages > 1 && (
        <div className="workspace-toolbar">
          <button type="button" className="workspace-soft-action" disabled={currentPage <= 1} onClick={() => setPage((p) => p - 1)}>
            Previous
          </button>
          <span>Page {currentPage} of {totalPages}</span>
          <button type="button" className="workspace-soft-action" disabled={currentPage >= totalPages} onClick={() => setPage((p) => p + 1)}>
            Next
          </button>
        </div>
      )}
    </div>
  );
}
