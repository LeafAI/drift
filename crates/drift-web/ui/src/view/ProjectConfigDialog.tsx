import { WorkspaceDialog } from "./WorkspaceUI";
import { useState, type FormEvent } from "react";
import type { ProjectConfig, ProjectRecord } from "../acp/client";

const MAX_INSTRUCTIONS_LEN = 8000;

export function looksLikeSecret(value: string): boolean {
  const lower = value.toLowerCase();
  return (
    lower.startsWith("sk-") ||
    lower.startsWith("bearer ") ||
    lower.includes("api_key=") ||
    lower.includes("apikey=") ||
    lower.includes("password=") ||
    lower.includes("secret=") ||
    lower.includes("access_token=")
  );
}

export function parseRefList(raw: string): string[] {
  return raw
    .split(",")
    .map((s) => s.trim())
    .filter((s) => s.length > 0);
}

export function validateProjectConfigForm(draft: {
  instructions: string;
  skills: string;
  mcpServers: string;
  defaultProvider: string;
  defaultModel: string;
}): string | null {
  if (draft.instructions.length > MAX_INSTRUCTIONS_LEN) {
    return `Instructions exceed ${MAX_INSTRUCTIONS_LEN} characters.`;
  }
  if (draft.instructions.includes("\0")) {
    return "Instructions must not contain NUL bytes.";
  }
  for (const [label, raw] of [
    ["skill", draft.skills],
    ["MCP server", draft.mcpServers],
  ] as const) {
    for (const ref of parseRefList(raw)) {
      if (ref.includes("/") || ref.includes("\\") || ref.includes("..")) {
        return `Invalid ${label} reference: ${ref}`;
      }
      if (looksLikeSecret(ref)) {
        return `${label} references must not contain credentials or secrets.`;
      }
    }
  }
  if (draft.defaultProvider.trim() && looksLikeSecret(draft.defaultProvider.trim())) {
    return "Default provider must be a configured name, not a secret.";
  }
  if (draft.defaultModel.trim() && looksLikeSecret(draft.defaultModel.trim())) {
    return "Default model must be a model name, not a secret.";
  }
  return null;
}

export interface ProjectConfigDialogProps {
  project: ProjectRecord;
  availableProviders?: readonly string[];
  onClose(): void;
  onSubmit(
    id: string,
    patch: { config: ProjectConfig; expectedRevision: number },
  ): Promise<ProjectRecord>;
}

export function ProjectConfigDialog({
  project,
  availableProviders,
  onClose,
  onSubmit,
}: ProjectConfigDialogProps) {
  const cfg = project.config;
  const [instructions, setInstructions] = useState(cfg?.instructions ?? "");
  const [skills, setSkills] = useState((cfg?.skills ?? []).join(", "));
  const [mcpServers, setMcpServers] = useState((cfg?.mcpServers ?? []).join(", "));
  const [defaultProvider, setDefaultProvider] = useState(cfg?.defaultProvider ?? "");
  const [defaultModel, setDefaultModel] = useState(cfg?.defaultModel ?? "");
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const validationError = validateProjectConfigForm({
    instructions,
    skills,
    mcpServers,
    defaultProvider,
    defaultModel,
  });

  const handleSubmit = async (event: FormEvent) => {
    event.preventDefault();
    if (validationError || submitting) return;
    setSubmitting(true);
    setError(null);
    const configDraft: {
      instructions?: string;
      skills?: string[];
      mcpServers?: string[];
      defaultProvider?: string;
      defaultModel?: string;
    } = {};
    if (instructions.trim()) configDraft.instructions = instructions.trim();
    const skillList = parseRefList(skills);
    if (skillList.length > 0) configDraft.skills = skillList;
    const mcpList = parseRefList(mcpServers);
    if (mcpList.length > 0) configDraft.mcpServers = mcpList;
    if (defaultProvider.trim()) configDraft.defaultProvider = defaultProvider.trim();
    if (defaultModel.trim()) configDraft.defaultModel = defaultModel.trim();

    try {
      await onSubmit(project.id, {
        config: configDraft,
        expectedRevision: project.revision,
      });
      onClose();
    } catch (err) {
      setError(err instanceof Error ? err.message : "Could not save project configuration.");
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <WorkspaceDialog className="project-folder-dialog" labelledBy="project-config-title" busy={submitting} onDismiss={onClose}>
      <form className="ws-project-form" onSubmit={(e) => void handleSubmit(e)}>
        <div className="modal-head">
          <h2 id="project-config-title">Project configuration — {project.name}</h2>
          <button type="button" className="icon-btn" disabled={submitting} onClick={onClose} aria-label="Close">×</button>
        </div>
        <div className="modal-body">
          <p className="workspace-description">
            Defaults apply to new sessions only. Precedence: explicit session selection &gt; project defaults &gt; global defaults. Leave fields blank to inherit global settings. Never paste API keys or secrets here.
          </p>
          <label className="project-folder-label" htmlFor="cfg-instructions">Project instructions</label>
          <textarea
            id="cfg-instructions"
            className="project-folder-input"
            rows={4}
            value={instructions}
            onChange={(e) => setInstructions(e.target.value)}
            placeholder="Optional instructions appended to new sessions in this project"
          />
          <label className="project-folder-label" htmlFor="cfg-skills">Default skills (comma-separated)</label>
          <input
            id="cfg-skills"
            className="project-folder-input"
            value={skills}
            onChange={(e) => setSkills(e.target.value)}
            placeholder="Inherit global skills"
          />
          <label className="project-folder-label" htmlFor="cfg-mcp">Default MCP servers (comma-separated)</label>
          <input
            id="cfg-mcp"
            className="project-folder-input"
            value={mcpServers}
            onChange={(e) => setMcpServers(e.target.value)}
            placeholder="Inherit global MCP servers"
          />
          <label className="project-folder-label" htmlFor="cfg-provider">Default provider</label>
          <input
            id="cfg-provider"
            className="project-folder-input"
            list={availableProviders && availableProviders.length > 0 ? "cfg-provider-list" : undefined}
            value={defaultProvider}
            onChange={(e) => setDefaultProvider(e.target.value)}
            placeholder="Inherit global provider"
          />
          {availableProviders && availableProviders.length > 0 && (
            <datalist id="cfg-provider-list">
              {availableProviders.map((name) => <option key={name} value={name} />)}
            </datalist>
          )}
          <label className="project-folder-label" htmlFor="cfg-model">Default model</label>
          <input
            id="cfg-model"
            className="project-folder-input"
            value={defaultModel}
            onChange={(e) => setDefaultModel(e.target.value)}
            placeholder="Inherit global model"
          />
          {(validationError || error) && (
            <p className="project-folder-error" role="alert">{validationError ?? error}</p>
          )}
        </div>
        <div className="modal-actions">
          <button type="button" className="workspace-soft-action" onClick={onClose} disabled={submitting}>
            Cancel
          </button>
          <button type="submit" className="workspace-primary" disabled={submitting || Boolean(validationError)}>
            {submitting ? "Saving…" : "Save configuration"}
          </button>
        </div>
      </form>
    </WorkspaceDialog>
  );
}
