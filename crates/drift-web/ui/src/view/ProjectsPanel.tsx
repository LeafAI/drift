import { EmptyState, PageAction, RowActions } from "./WorkspaceUI";
import { useMemo, useState } from "react";
import type { ProjectRecord } from "../acp/client";
import type { SessionSummary } from "../acp/types";

export interface ProjectSummaryRow {
  readonly id: string;
  readonly name: string;
  readonly path: string;
  readonly archived: boolean;
  readonly registered: boolean;
  readonly sessionCount: number;
  readonly activeSessions: number;
  readonly dirExists: boolean;
}

export function buildProjectRows(
  registeredProjects: readonly ProjectRecord[],
  sessionGroups: readonly { path: string; items: readonly SessionSummary[] }[],
  includeArchived: boolean,
): ProjectSummaryRow[] {
  const byPath = new Map<string, ProjectSummaryRow>();

  for (const reg of registeredProjects) {
    if (!includeArchived && reg.archived) continue;
    const matched = sessionGroups.find((g) => g.path === reg.canonicalDir);
    const items = matched?.items ?? [];
    byPath.set(reg.canonicalDir, {
      id: reg.id,
      name: reg.name || reg.canonicalDir,
      path: reg.canonicalDir,
      archived: Boolean(reg.archived),
      registered: true,
      sessionCount: items.length,
      activeSessions: items.filter((s) => s.active).length,
      dirExists: true,
    });
  }

  for (const group of sessionGroups) {
    if (byPath.has(group.path)) continue;
    if (!includeArchived) {
      // Unregistered session folders remain visible if they have sessions
    }
    byPath.set(group.path, {
      id: `folder:${group.path}`,
      name: group.path.split(/[\\/]/).filter(Boolean).pop() || "Folder",
      path: group.path,
      archived: false,
      registered: false,
      sessionCount: group.items.length,
      activeSessions: group.items.filter((s) => s.active).length,
      dirExists: true,
    });
  }

  return Array.from(byPath.values());
}

export function validateProjectPath(path: string): string | null {
  const trimmed = path.trim();
  if (!trimmed) return "Project directory path is required.";
  if (trimmed.includes("..")) return "Path traversal segments (..) are not allowed.";
  return null;
}

interface Props {
  registeredProjects: readonly ProjectRecord[];
  sessionGroups: readonly { path: string; items: readonly SessionSummary[] }[];
  onSelectProject?(projectId: string | null): void;
  onOpenCreateProject?(): void;
  onOpenDiscoverProjects?(): void;
  onOpenEditProject?(project: ProjectRecord): void;
  onToggleArchiveProject?(project: ProjectRecord): void;
  onConfigureProject?(project: ProjectRecord): void;
  onNewSession(folder?: string): void;
  onNewSessionWithProject?(folder: string, projectId: string): void;
  onOpenSession(id: string): void;
}

export function ProjectsPanel({
  registeredProjects,
  sessionGroups,
  onSelectProject,
  onOpenCreateProject,
  onOpenDiscoverProjects,
  onOpenEditProject,
  onToggleArchiveProject,
  onConfigureProject,
  onNewSession,
  onNewSessionWithProject,
  onOpenSession,
}: Props) {
  const [query, setQuery] = useState("");
  const [includeArchived, setIncludeArchived] = useState(false);
  const [onlyRegistered, setOnlyRegistered] = useState(false);
  const [expandedPath, setExpandedPath] = useState<string | null>(null);
  const [pathWarning, setPathWarning] = useState<string | null>(null);

  const rows = useMemo(
    () => buildProjectRows(registeredProjects, sessionGroups, includeArchived),
    [registeredProjects, sessionGroups, includeArchived],
  );

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    return rows.filter((r) => {
      if (onlyRegistered && !r.registered) return false;
      if (!q) return true;
      return r.name.toLowerCase().includes(q) || r.path.toLowerCase().includes(q);
    });
  }, [rows, query, onlyRegistered]);

  const regById = useMemo(
    () => new Map(registeredProjects.map((p) => [p.id, p])),
    [registeredProjects],
  );

  return (
    <div className="workspace-projects">
      {pathWarning && <div className="banner error" role="alert">{pathWarning}</div>}
      <p className="workspace-description">
        Registered projects and session folders. Historical sessions remain readable even when a project
        is archived or its directory is missing.
      </p>

      <div className="workspace-toolbar">
        <input name="projects-panel-search-projects"
          type="search"
          aria-label="Search projects"
          placeholder="Filter by project name or path"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
        />
        <label className="workspace-checkbox">
          <input name="projects-panel-include-archived"
            type="checkbox"
            checked={includeArchived}
            onChange={(e) => setIncludeArchived(e.target.checked)}
          />
          Show archived
        </label>
        <label className="workspace-checkbox">
          <input name="projects-panel-only-registered"
            type="checkbox"
            checked={onlyRegistered}
            onChange={(e) => setOnlyRegistered(e.target.checked)}
          />
          Registered only
        </label>
        {onOpenDiscoverProjects && (
          <button type="button" className="workspace-secondary" onClick={() => onOpenDiscoverProjects()}>
            Import folders
          </button>
        )}
        {onOpenCreateProject && (
          <PageAction onClick={() => onOpenCreateProject()}>
            + New project
          </PageAction>
        )}
      </div>
      {(() => {
        const regActive = registeredProjects.filter((p) => !p.archived).length;
        const regArchived = registeredProjects.filter((p) => p.archived).length;
        const regPaths = new Set(registeredProjects.map((p) => p.canonicalDir));
        const unregistered = sessionGroups.filter((g) => !regPaths.has(g.path)).length;
        return (
          <div className="workspace-project-summary" role="status">
            <span>Registered: <strong>{regActive}</strong></span>
            <span>Archived: <strong>{regArchived}</strong></span>
            <span>Unregistered folders: <strong>{unregistered}</strong></span>
          </div>
        );
      })()}

      {filtered.length === 0 ? (
        <EmptyState>No projects match the current filter.</EmptyState>
      ) : (
        <div className="workspace-project-list">
          {filtered.map((row) => {
            const reg = regById.get(row.id);
            const group = sessionGroups.find((g) => g.path === row.path);
            const isExpanded = expandedPath === row.path;
            return (
              <div key={row.path} className="workspace-project">
                <div className="workspace-project-heading">
                  <div>
                    <strong title={row.path}>{row.name}</strong>
                    <small>
                      {row.name !== row.path && <>{row.path} · </>} {row.registered ? "registered" : "unregistered folder"} ·{" "}
                      {row.archived ? "archived" : "active"} · {row.sessionCount} sessions (
                      {row.activeSessions} active)
                    </small>
                  </div>
                  <div className="workspace-toolbar">
                    <button
                      type="button"
                      className="workspace-soft-action"
                      disabled={row.archived}
                      onClick={() => {
                        const err = validateProjectPath(row.path);
                        if (err) {
                          setPathWarning(err);
                          return;
                        }
                        setPathWarning(null);
                        if (reg && onNewSessionWithProject) {
                          onNewSessionWithProject(row.path, reg.id);
                        } else {
                          onNewSession(row.path);
                        }
                      }}
                    >
                      + New session
                    </button>
                    <RowActions label={`Actions for ${row.name}`}>
                      {reg && onSelectProject && (
                        <button
                          type="button"
                          className="workspace-soft-action"
                          onClick={() => onSelectProject(reg.id)}
                        >
                          Details
                        </button>
                      )}
                      {reg && onConfigureProject && (
                        <button
                          type="button"
                          className="workspace-soft-action"
                          onClick={() => onConfigureProject(reg)}
                        >
                          Configure
                        </button>
                      )}
                      {reg && onOpenEditProject && (
                        <button
                          type="button"
                          className="workspace-soft-action"
                          onClick={() => onOpenEditProject(reg)}
                        >
                          Edit
                        </button>
                      )}
                      <button
                        type="button"
                        className="workspace-soft-action"
                        onClick={() => setExpandedPath(isExpanded ? null : row.path)}
                      >
                        {isExpanded ? "Hide sessions" : "Sessions"}
                      </button>
                      {reg && onToggleArchiveProject && (
                        <>
                          <div className="ws-actions-divider" role="separator" />
                          <button
                            type="button"
                            className="workspace-soft-action"
                            onClick={() => onToggleArchiveProject(reg)}
                          >
                            {reg.archived ? "Restore" : "Archive"}
                          </button>
                        </>
                      )}
                    </RowActions>
                  </div>
                </div>
                {isExpanded && group && group.items.length > 0 && (
                  <ul className="workspace-history">
                    {group.items.map((s) => (
                      <li key={s.id}>
                        <button type="button" className="workspace-session-open" onClick={() => onOpenSession(s.id)}>
                          {s.title} ({s.active ? "active" : "historical"})
                        </button>
                      </li>
                    ))}
                  </ul>
                )}
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
