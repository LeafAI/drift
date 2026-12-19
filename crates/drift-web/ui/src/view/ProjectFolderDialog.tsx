import { useEffect, useMemo, useState } from "react";
import type { SessionSummary } from "../acp/types";

/** The selected directory must refer to the *server's* filesystem, not a browser path. */
export function isAbsoluteProjectFolder(value: string): boolean {
  const path = value.trim();
  return path.startsWith("/") || /^[a-zA-Z]:[\\/]/.test(path) || path.startsWith("\\\\");
}

export function recentProjectFolders(sessions: readonly SessionSummary[]): string[] {
  const unique = new Set<string>();
  for (const session of sessions) {
    const path = session.cwd.trim();
    if (isAbsoluteProjectFolder(path)) unique.add(path);
  }
  return [...unique].slice(0, 15);
}

interface Props {
  sessions: readonly SessionSummary[];
  initialPath?: string;
  withProvider: boolean;
  error?: string | null;
  onClose(): void;
  onCreate(projectFolder: string): Promise<boolean>;
}

export function ProjectFolderDialog({ sessions, initialPath = "", withProvider, error, onClose, onCreate }: Props) {
  const [path, setPath] = useState(initialPath);
  const [submitting, setSubmitting] = useState(false);
  const [localError, setLocalError] = useState<string | null>(null);
  const [attempted, setAttempted] = useState(false);
  const projects = useMemo(() => recentProjectFolders(sessions), [sessions]);
  const valid = isAbsoluteProjectFolder(path);

  useEffect(() => {
    const escape = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !submitting) { event.preventDefault(); onClose(); }
    };
    window.addEventListener("keydown", escape);
    return () => window.removeEventListener("keydown", escape);
  }, [onClose, submitting]);

  async function submit(event: React.FormEvent) {
    event.preventDefault();
    if (!valid || submitting) return;
    setSubmitting(true);
    setAttempted(true);
    setLocalError(null);
    try {
      if (!await onCreate(path.trim())) setLocalError("Could not create the session. Verify the folder exists and is accessible to Drift.");
    } catch {
      setLocalError("Could not create the session. Verify the folder exists and is accessible to Drift.");
    } finally {
      setSubmitting(false);
    }
  }

  return (
    <div className="scrim" role="presentation" onClick={(event) => { if (event.target === event.currentTarget && !submitting) onClose(); }}>
      <div className="dialog project-folder-dialog" role="dialog" aria-modal="true" aria-labelledby="project-folder-title">
        <header><h2 id="project-folder-title">New session</h2></header>
        <form onSubmit={(event) => void submit(event)} className="project-folder-form">
          <p className="project-folder-hint">Select a project folder on the machine running Drift. Every session needs an existing project directory.</p>
          {projects.length > 0 && <div className="project-folder-suggestions">
            <span className="project-folder-label">Recent project folders</span>
            <div className="project-folder-options">
              {projects.map((folder) => <button type="button" key={folder}
                aria-pressed={path.trim() === folder} title={folder} disabled={submitting}
                onClick={() => { setPath(folder); setLocalError(null); }}>{folder}</button>)}
            </div>
          </div>}
          <label className="field">
            <span>Project folder <span aria-hidden="true">*</span></span>
            <input type="text" aria-label="Project folder" autoFocus required spellCheck={false}
              placeholder="/Users/you/src/project" value={path} disabled={submitting}
              aria-invalid={path.trim().length > 0 && !valid}
              onChange={(event) => { setPath(event.target.value); setLocalError(null); }} />
          </label>
          <p className="project-folder-hint">Enter an absolute path to an existing directory. A browser folder picker cannot select folders on a remote Drift server.</p>
          {path.trim() && !valid && <p className="project-folder-error" role="alert">Enter an absolute folder path.</p>}
          {attempted && (localError || error) && <p className="project-folder-error" role="alert">{error || localError}</p>}
          <div className="actions">
            <button type="button" onClick={onClose} disabled={submitting}>Cancel</button>
            <button type="submit" className="primary" disabled={!valid || submitting}>
              {submitting ? "Creating…" : withProvider ? "Continue to provider" : "Create session"}
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}
