import { WorkspaceDialog } from "./WorkspaceUI";
import { useEffect, useState, type CSSProperties } from "react";
import type { DiscoverProjectsResult, ImportProjectsResult } from "../acp/client";

const listStyle: CSSProperties = {
  display: "flex",
  flexDirection: "column",
  gap: "8px",
};

const rowStyle: CSSProperties = {
  border: "1px solid var(--line)",
  borderRadius: "8px",
  padding: "10px 12px",
  display: "flex",
  alignItems: "flex-start",
  gap: "10px",
};

const monoStyle: CSSProperties = {
  fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace",
  fontSize: "12px",
  overflowWrap: "anywhere",
};

export interface ProjectImportDialogProps {
  onDiscover(): Promise<DiscoverProjectsResult>;
  onImport(directories: string[]): Promise<ImportProjectsResult>;
  onClose(): void;
  onImported?(result: ImportProjectsResult): void;
  initialData?: DiscoverProjectsResult;
}

export function ProjectImportDialog({
  onDiscover,
  onImport,
  onClose,
  onImported,
  initialData,
}: ProjectImportDialogProps) {
  const [data, setData] = useState<DiscoverProjectsResult | null>(initialData ?? null);
  const [loading, setLoading] = useState(!initialData);
  const [error, setError] = useState<string | null>(null);
  const [importing, setImporting] = useState(false);
  const [selected, setSelected] = useState<Set<string>>(() => {
    const initial = new Set<string>();
    if (initialData) {
      for (const c of initialData.candidates) {
        if (!c.alreadyRegistered) initial.add(c.canonicalDir);
      }
    }
    return initial;
  });
  const [summary, setSummary] = useState<string | null>(null);

  const load = async () => {
    setLoading(true);
    setError(null);
    setSummary(null);
    try {
      const result = await onDiscover();
      setData(result);
      const next = new Set<string>();
      for (const c of result.candidates) {
        if (!c.alreadyRegistered) next.add(c.canonicalDir);
      }
      setSelected(next);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Could not discover historical projects.");
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    if (!initialData) void load();
  }, []);

  const toggle = (dir: string) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(dir)) next.delete(dir);
      else next.add(dir);
      return next;
    });
  };

  const handleImport = async () => {
    if (selected.size === 0 || importing) return;
    setImporting(true);
    setError(null);
    try {
      const result = await onImport(Array.from(selected));
      const createdCount = result.imported.filter((i) => i.created).length;
      const assocCount = result.imported.reduce((sum, i) => sum + i.associatedSessions, 0);
      setSummary(
        `Imported ${createdCount} new project${createdCount === 1 ? "" : "s"} (${result.imported.length} total checked, ${assocCount} historical session${assocCount === 1 ? "" : "s"} linked).`,
      );
      onImported?.(result);
      const refreshed = await onDiscover();
      setData(refreshed);
      setSelected(new Set());
    } catch (err) {
      setError(err instanceof Error ? err.message : "Import failed.");
    } finally {
      setImporting(false);
    }
  };

  const unregisteredCount = data?.candidates.filter((c) => !c.alreadyRegistered).length ?? 0;

  return (
    <WorkspaceDialog className="project-folder-dialog" labelledBy="project-import-title" busy={importing} onDismiss={onClose}>
      <div className="ws-project-form">
        <div className="modal-head">
          <h2 id="project-import-title">Discover historical projects</h2>
          <button type="button" className="icon-btn" disabled={importing} onClick={onClose} aria-label="Close">×</button>
        </div>
        <div className="modal-body">
          <p className="workspace-description">
            Scan your historical sessions for accessible working directories. Existing session data is preserved and repeated imports create no duplicates.
          </p>
          {loading && <p className="workspace-description" role="status">Scanning session directories…</p>}
          {error && <p className="project-folder-error" role="alert">{error}</p>}
          {summary && <p className="workspace-description" role="status">{summary}</p>}
          {!loading && data && data.candidates.length === 0 && data.skipped.length === 0 && (
            <p className="workspace-empty">No historical session directories found.</p>
          )}
          {!loading && data && data.candidates.length > 0 && (
            <div style={listStyle}>
              <strong className="project-folder-label">
                Candidates ({unregisteredCount} unregistered / {data.candidates.length} total)
              </strong>
              {data.candidates.map((c) => (
                <label key={c.canonicalDir} style={rowStyle}>
                  <input name="project-import-dialog-c-already-registered"
                    type="checkbox"
                    disabled={c.alreadyRegistered || importing}
                    checked={c.alreadyRegistered || selected.has(c.canonicalDir)}
                    onChange={() => toggle(c.canonicalDir)}
                  />
                  <div>
                    <div>
                      <strong>{c.suggestedName}</strong>{" "}
                      <span className="workspace-label">
                        {c.sessionCount} session{c.sessionCount === 1 ? "" : "s"}
                      </span>{" "}
                      {c.alreadyRegistered && <span className="workspace-label">Already registered</span>}
                    </div>
                    <div style={monoStyle}>{c.canonicalDir}</div>
                  </div>
                </label>
              ))}
            </div>
          )}
          {!loading && data && data.skipped.length > 0 && (
            <div style={listStyle}>
              <strong className="project-folder-label">Skipped ({data.skipped.length})</strong>
              {data.skipped.map((s) => (
                <div key={s.directory} style={rowStyle}>
                  <div>
                    <div style={monoStyle}>{s.directory}</div>
                    <p className="workspace-description">
                      {s.reason} ({s.sessionCount} session{s.sessionCount === 1 ? "" : "s"})
                    </p>
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>
        <div className="modal-actions">
          <button type="button" className="workspace-soft-action" onClick={() => void load()} disabled={loading || importing}>
            Rescan
          </button>
          <button type="button" className="workspace-soft-action" onClick={onClose} disabled={importing}>
            Close
          </button>
          <button
            type="button"
            className="workspace-primary"
            onClick={() => void handleImport()}
            disabled={loading || importing || selected.size === 0}
          >
            {importing ? "Importing…" : `Import selected (${selected.size})`}
          </button>
        </div>
      </div>
    </WorkspaceDialog>
  );
}
