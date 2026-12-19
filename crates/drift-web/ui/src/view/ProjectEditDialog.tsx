import { useEffect, useState, type CSSProperties, type FormEvent } from "react";
import type { ProjectRecord } from "../acp/client";

const MAX_NAME_LEN = 120;
const MAX_DESCRIPTION_LEN = 2000;

const monoStyle: CSSProperties = { fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace" };
const monoWrapStyle: CSSProperties = { ...monoStyle, overflowWrap: "anywhere" };

export function validateProjectEdit(name: string, description: string): string | null {
  const trimmedName = name.trim();
  if (!trimmedName) return "Display name is required.";
  if (trimmedName.length > MAX_NAME_LEN) {
    return `Display name must be at most ${MAX_NAME_LEN} characters.`;
  }
  if (/[\u0000-\u001f\u007f]/.test(trimmedName)) {
    return "Display name cannot contain control characters.";
  }
  if (description.trim().length > MAX_DESCRIPTION_LEN) {
    return `Description must be at most ${MAX_DESCRIPTION_LEN} characters.`;
  }
  return null;
}

export function formatProjectEditError(err: unknown): string {
  const raw = err instanceof Error ? err.message : String(err);
  if (/conflict|modified concurrently|revision/i.test(raw)) {
    return "This project was updated in another window or session. Reload the latest version and try again.";
  }
  if (/not found|unauthorized|forbidden/i.test(raw)) {
    return "This project is unavailable or you do not have permission to edit it.";
  }
  return raw || "Could not save project changes.";
}

export interface ProjectEditDialogProps {
  project: ProjectRecord;
  onClose(): void;
  onSubmit(
    id: string,
    patch: { name: string; description: string; expectedRevision: number },
  ): Promise<ProjectRecord>;
  onReload?(id: string): Promise<ProjectRecord>;
}

export function ProjectEditDialog({ project, onClose, onSubmit, onReload }: ProjectEditDialogProps) {
  const [name, setName] = useState(project.name);
  const [description, setDescription] = useState(project.description);
  const [revision, setRevision] = useState(project.revision);
  const [error, setError] = useState<string | null>(null);
  const [conflict, setConflict] = useState(false);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !saving) onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose, saving]);

  const handleSubmit = async (event: FormEvent) => {
    event.preventDefault();
    const validationError = validateProjectEdit(name, description);
    if (validationError) {
      setError(validationError);
      return;
    }
    setSaving(true);
    setError(null);
    setConflict(false);
    try {
      await onSubmit(project.id, {
        name: name.trim(),
        description: description.trim(),
        expectedRevision: revision,
      });
      onClose();
    } catch (err) {
      const message = formatProjectEditError(err);
      setError(message);
      setConflict(/another window|revision/i.test(message));
    } finally {
      setSaving(false);
    }
  };

  const handleReload = async () => {
    if (!onReload) return;
    setSaving(true);
    setError(null);
    try {
      const latest = await onReload(project.id);
      setName(latest.name);
      setDescription(latest.description);
      setRevision(latest.revision);
      setConflict(false);
    } catch (err) {
      setError(formatProjectEditError(err));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="backdrop" onClick={() => { if (!saving) onClose(); }}>
      <div
        className="dialog project-folder-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="project-edit-title"
        onClick={(event) => event.stopPropagation()}
      >
        <div className="dialog-head">
          <h2 id="project-edit-title">Edit project</h2>
          <button type="button" className="icon-btn" onClick={onClose} disabled={saving} aria-label="Close">×</button>
        </div>
        <form className="project-folder-form" onSubmit={handleSubmit}>
          <div className="field">
            <span className="project-folder-label">Project ID</span>
            <p className="project-folder-hint" style={monoStyle}>
              {project.id} (rev {revision})
            </p>
          </div>
          <div className="field">
            <span className="project-folder-label">Directory (immutable)</span>
            <p className="project-folder-hint" style={monoWrapStyle}>
              {project.canonicalDir}
            </p>
          </div>
          <label className="field">
            <span className="project-folder-label">Display name</span>
            <input name="project-edit-dialog-name"
              type="text"
              value={name}
              onChange={(event) => setName(event.target.value)}
              maxLength={MAX_NAME_LEN}
              disabled={saving}
              autoFocus
              required
            />
          </label>
          <label className="field">
            <span className="project-folder-label">Description</span>
            <textarea name="project-edit-dialog-description"
              value={description}
              onChange={(event) => setDescription(event.target.value)}
              maxLength={MAX_DESCRIPTION_LEN}
              rows={3}
              disabled={saving}
            />
          </label>
          {error && <p className="project-folder-error" role="alert">{error}</p>}
          <div className="dialog-foot">
            {conflict && onReload && (
              <button type="button" className="workspace-soft-action" onClick={handleReload} disabled={saving}>
                Reload latest
              </button>
            )}
            <button type="button" className="workspace-soft-action" onClick={onClose} disabled={saving}>
              Cancel
            </button>
            <button type="submit" className="workspace-primary" disabled={saving}>
              {saving ? "Saving…" : "Save changes"}
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}
