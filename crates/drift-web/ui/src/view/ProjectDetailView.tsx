import type { CSSProperties } from "react";
import type { ProjectRecord } from "../acp/client";
import type { SessionSummary } from "../acp/types";

const monoWrapStyle: CSSProperties = {
  fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace",
  fontSize: "12px",
  overflowWrap: "anywhere",
};

const cardStyle: CSSProperties = {
  border: "1px solid var(--line)",
  borderRadius: "10px",
  padding: "14px 16px",
  display: "flex",
  flexDirection: "column",
  gap: "10px",
};

const metaGridStyle: CSSProperties = {
  display: "grid",
  gridTemplateColumns: "repeat(auto-fit, minmax(180px, 1fr))",
  gap: "10px",
  fontSize: "12px",
};

export interface SplitProjectSessions {
  readonly active: readonly SessionSummary[];
  readonly historical: readonly SessionSummary[];
}

/** Partitions owner-scoped sessions matching `canonicalDir` into active vs. historical. */
export function splitProjectSessions(
  sessions: readonly SessionSummary[],
  canonicalDir: string,
  openIds: ReadonlySet<string> = new Set(),
): SplitProjectSessions {
  const normalized = canonicalDir.replace(/\/+$/, "");
  const matching = sessions.filter((s) => s.cwd.replace(/\/+$/, "") === normalized);
  const active: SessionSummary[] = [];
  const historical: SessionSummary[] = [];
  for (const s of matching) {
    if (s.active === true || openIds.has(s.id)) active.push(s);
    else historical.push(s);
  }
  return { active, historical };
}

function formatTimestamp(iso?: string): string {
  if (!iso) return "—";
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleString();
}

export interface ProjectDetailViewProps {
  project: ProjectRecord | null;
  sessions: readonly SessionSummary[];
  openIds?: ReadonlySet<string>;
  loading?: boolean;
  error?: string | null;
  onBack(): void;
  onRetry?(): void;
  onNewSession(directory: string): void;
  onOpenSession(sessionId: string): void;
  onEdit?(project: ProjectRecord): void;
  onToggleArchive?(project: ProjectRecord): void;
  onConfigure?(project: ProjectRecord): void;
}

export function ProjectDetailView({
  project,
  sessions,
  openIds,
  loading,
  error,
  onBack,
  onRetry,
  onNewSession,
  onOpenSession,
  onEdit,
  onToggleArchive,
  onConfigure,
}: ProjectDetailViewProps) {
  if (loading) {
    return (
      <div style={cardStyle} role="status" aria-live="polite">
        <div className="workspace-toolbar">
          <button type="button" className="workspace-soft-action" onClick={onBack}>← Back to projects</button>
        </div>
        <p className="workspace-description">Loading project details…</p>
      </div>
    );
  }

  if (error || !project) {
    return (
      <div style={cardStyle} role="alert">
        <div className="workspace-toolbar">
          <button type="button" className="workspace-soft-action" onClick={onBack}>← Back to projects</button>
          {onRetry && (
            <button type="button" className="workspace-soft-action" onClick={onRetry}>Retry</button>
          )}
        </div>
        <p className="project-folder-error">{error ?? "Project not found or unavailable."}</p>
      </div>
    );
  }

  const { active, historical } = splitProjectSessions(sessions, project.canonicalDir, openIds);
  const totalSessions = active.length + historical.length;

  return (
    <div style={cardStyle} aria-label={`Project details for ${project.name}`}>
      <div className="workspace-toolbar">
        <button type="button" className="workspace-soft-action" onClick={onBack}>← Back to projects</button>
        <button
          type="button"
          className="workspace-primary"
          disabled={project.archived}
          onClick={() => onNewSession(project.canonicalDir)}
        >
          + New session
        </button>
        {onEdit && (
          <button type="button" className="workspace-soft-action" onClick={() => onEdit(project)}>
            Edit
          </button>
        )}
        {onConfigure && (
          <button type="button" className="workspace-soft-action" onClick={() => onConfigure(project)}>
            Configure
          </button>
        )}
        {onToggleArchive && (
          <button type="button" className="workspace-soft-action" onClick={() => onToggleArchive(project)}>
            {project.archived ? "Restore" : "Archive"}
          </button>
        )}
      </div>
      {project.archived && (
        <p className="workspace-description" role="note">
          This project is archived. Existing sessions remain accessible, and new sessions are disabled until you restore it.
        </p>
      )}

      <div className="workspace-project-heading">
        <strong>{project.name}</strong>
        <span className="workspace-label">{project.archived ? "Archived" : "Active"}</span>
      </div>

      <p style={monoWrapStyle}>{project.canonicalDir}</p>
      <p className="workspace-description">
        {project.description ? project.description : "No description provided."}
      </p>

      <div style={metaGridStyle}>
        <div>
          <span className="project-folder-label">Project ID</span>
          <div style={monoWrapStyle}>{project.id}</div>
        </div>
        <div>
          <span className="project-folder-label">Created</span>
          <div>{formatTimestamp(project.createdAt)}</div>
        </div>
        <div>
          <span className="project-folder-label">Updated</span>
          <div>{formatTimestamp(project.updatedAt)}</div>
        </div>
        {project.archived && project.archivedAt && (
          <div>
            <span className="project-folder-label">Archived</span>
            <div>{formatTimestamp(project.archivedAt)}</div>
          </div>
        )}
      </div>

      <div>
        <span className="project-folder-label">Sessions ({totalSessions})</span>
        {totalSessions === 0 ? (
          <p className="workspace-empty">No sessions yet for this project. Start one above.</p>
        ) : (
          <div style={cardStyle}>
            <span className="project-folder-label">Active sessions ({active.length})</span>
            {active.length === 0 ? (
              <p className="workspace-description">No active sessions.</p>
            ) : (
              active.map((s) => (
                <div key={s.id} className="workspace-session-row">
                  <button type="button" className="workspace-soft-action" onClick={() => onOpenSession(s.id)}>
                    {s.title}
                  </button>
                  <span className="workspace-label">Active</span>
                </div>
              ))
            )}
            <span className="project-folder-label">Historical sessions ({historical.length})</span>
            {historical.length === 0 ? (
              <p className="workspace-description">No historical sessions.</p>
            ) : (
              historical.map((s) => (
                <div key={s.id} className="workspace-session-row">
                  <button type="button" className="workspace-soft-action" onClick={() => onOpenSession(s.id)}>
                    {s.title}
                  </button>
                  <span className="workspace-label">Historical</span>
                </div>
              ))
            )}
          </div>
        )}
      </div>
    </div>
  );
}
