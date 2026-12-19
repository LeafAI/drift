import { useEffect, useMemo, useRef, useState } from "react";
import type { SessionSummary } from "../acp/types";
import type { ProjectDirResult } from "../acp/client";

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
  listProjectDirs?(sessionId: string | null, path: string): Promise<ProjectDirResult>;
  createProjectDir?(sessionId: string | null, path: string, name: string): Promise<{root:string;path:string}>;
  allowServerWorkspace?: boolean;
  initialPath?: string;
  withProvider: boolean;
  error?: string | null;
  onClose(): void;
  onCreate(projectFolder: string): Promise<boolean>;
}

export function ProjectFolderDialog({ sessions, listProjectDirs, createProjectDir, allowServerWorkspace = false, initialPath = "", withProvider, error, onClose, onCreate }: Props) {
  const [path, setPath] = useState(initialPath);
  const [submitting, setSubmitting] = useState(false);
  const [localError, setLocalError] = useState<string | null>(null);
  const [attempted, setAttempted] = useState(false);
  const projects = useMemo(() => recentProjectFolders(sessions), [sessions]);
  const browseSources = useMemo(() => {
    const unique = new Set<string>();
    return sessions.filter((s) => {
      // In multi-user mode a closed session may no longer have an owned,
      // live connection. Only offer roots the server can authorize.
      if (!allowServerWorkspace && !s.active) return false;
      if (!isAbsoluteProjectFolder(s.cwd) || unique.has(s.cwd)) return false;
      unique.add(s.cwd);
      return true;
    });
  }, [sessions, allowServerWorkspace]);
  const [browseOpen, setBrowseOpen] = useState(false);
  const [browseSessionId, setBrowseSessionId] = useState<string | null>(
    () => sessions.find((s) => initialPath && s.cwd === initialPath)?.id ??
      (!allowServerWorkspace ? browseSources[0]?.id ?? null : null),
  );
  const [browsePath, setBrowsePath] = useState("");
  const [browseResult, setBrowseResult] = useState<ProjectDirResult | null>(null);
  const [browseError, setBrowseError] = useState<string | null>(null);
  const [browseLoading, setBrowseLoading] = useState(false);
  const [createOpen, setCreateOpen] = useState(false);
  const [folderName, setFolderName] = useState("");
  const [creating, setCreating] = useState(false);
  const [createError, setCreateError] = useState<string | null>(null);
  const loaderRef = useRef(listProjectDirs);
  loaderRef.current = listProjectDirs;
  const valid = isAbsoluteProjectFolder(path);

  useEffect(() => {
    if (!browseOpen || !loaderRef.current) return;
    let alive = true;
    setBrowseLoading(true);
    setBrowseError(null);
    setBrowseResult(null);
    void loaderRef.current(browseSessionId, browsePath)
      .then((result) => { if (alive) setBrowseResult(result); })
      .catch(() => { if (alive) setBrowseError("Unable to browse this project. Choose an existing project or enter an absolute path manually."); })
      .finally(() => { if (alive) setBrowseLoading(false); });
    return () => { alive = false; };
  }, [browseOpen, browseSessionId, browsePath]);

  async function createSubfolder() {
    if (!createProjectDir || !browseResult || creating || !folderName.trim() ||
        folderName !== folderName.trim() || folderName.startsWith(".") ||
        /[\\/\x00-\x1f]/.test(folderName) || folderName.length > 120) return;
    setCreating(true);
    setCreateError(null);
    try {
      const created = await createProjectDir(browseSessionId, browsePath, folderName);
      setCreateOpen(false);
      setFolderName("");
      setBrowsePath(created.path);
    } catch {
      setCreateError("Unable to create this directory. Check the name, existing folders and permissions.");
    } finally {
      setCreating(false);
    }
  }

  const currentBrowseFolder = browseResult ?
    `${browseResult.root.replace(/[\\/]+$/, "")}${browseResult.path ? `/${browseResult.path}` : ""}`.replace(/^\/\//, "/") || "/" : null;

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
          {listProjectDirs && (allowServerWorkspace || browseSources.length > 0) && <div className="project-browser">
            <button type="button" className="project-browse-toggle" aria-expanded={browseOpen}
              onClick={() => setBrowseOpen(!browseOpen)} disabled={submitting}>
              {browseOpen ? "Hide folder browser" : "Browse server folders…"}
            </button>
            {browseOpen && <div className="project-browser-content">
              <label className="field"><span>Browse within</span>
                <select name="project-folder-dialog-browse-project-root" aria-label="Browse project root" value={browseSessionId ?? ""} disabled={submitting}
                  onChange={(event) => { setBrowseSessionId(event.target.value || null); setBrowsePath(""); }}>
                  {allowServerWorkspace && <option value="">Server workspace</option>}
                  {browseSources.map((s) => <option key={s.id} value={s.id}>{s.cwd}</option>)}
                </select>
              </label>
              <div className="project-browser-location">
                <span title={currentBrowseFolder ?? ""}>{currentBrowseFolder ?? "Loading folder…"}</span>
                <button type="button" disabled={!browsePath || browseLoading}
                  onClick={() => setBrowsePath(browsePath.split("/").slice(0, -1).join("/"))}>Up</button>
              </div>
              {browseError && <p className="project-folder-error" role="status">{browseError}</p>}
              {browseLoading && <p className="project-folder-hint" role="status">Loading folders…</p>}
              {browseResult && <>
                <div className="project-browser-directories" role="list" aria-label="Server directories">
                  {browseResult.entries.map((dir) =>
                    <div role="listitem" key={dir.path}>
                      <button type="button" disabled={submitting}
                        onClick={() => setBrowsePath(dir.path)}><span aria-hidden="true">▸</span> {dir.name}</button>
                    </div>)}
                  {browseResult.entries.length === 0 && <p className="project-folder-hint">No subdirectories here.</p>}
                </div>
                {browseResult.truncated && <p className="project-folder-hint">Only the first 150 directories are shown.</p>}
                {createProjectDir && <div className="project-browser-create">
                  <button type="button" onClick={() => { setCreateOpen(!createOpen); setCreateError(null); }} disabled={submitting || creating}>
                    {createOpen ? "Cancel new folder" : "+ New folder"}
                  </button>
                  {createOpen && <div className="project-browser-create-fields">
                    <input name="new-folder" type="text" aria-label="New folder name" placeholder="New project folder"
                      value={folderName} disabled={creating} onChange={(event) => setFolderName(event.target.value)}
                      onKeyDown={(event) => { if (event.key === "Enter") { event.preventDefault(); void createSubfolder(); } }} />
                    <button type="button" onClick={() => void createSubfolder()}
                      disabled={creating || !folderName.trim() || folderName !== folderName.trim() ||
                        folderName.startsWith(".") || /[\\/\x00-\x1f]/.test(folderName) || folderName.length > 120}>
                      {creating ? "Creating…" : "Create folder"}
                    </button>
                  </div>}
                  {createError && <p role="alert" className="project-folder-error">{createError}</p>}
                </div>}
                <button type="button" className="project-browser-select" disabled={!currentBrowseFolder || submitting}
                  onClick={() => { if (currentBrowseFolder) { setPath(currentBrowseFolder); setLocalError(null); setBrowseOpen(false); } }}>
                  Use this folder
                </button>
              </>}
            </div>}
          </div>}
          <label className="field">
            <span>Project folder <span aria-hidden="true">*</span></span>
            <input name="project-folder-dialog-project-folder" type="text" aria-label="Project folder" autoFocus required spellCheck={false}
              placeholder="/Users/you/src/project" value={path} disabled={submitting}
              aria-invalid={path.trim().length > 0 && !valid}
              onChange={(event) => { setPath(event.target.value); setLocalError(null); }} />
          </label>
          <p className="project-folder-hint">Enter an absolute directory path or use Browse to explore folders on the Drift server, not on your computer.</p>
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
