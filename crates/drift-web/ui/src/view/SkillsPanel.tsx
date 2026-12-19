import { WorkspaceDialog, PageAction } from "./WorkspaceUI";
import { useMemo, useState } from "react";
import type { WorkspaceInventory } from "../acp/client";

export type SkillScope = "global" | "project";
export type SkillOrigin = "managed" | "external";
export type SkillPrecedence = "inherited" | "overridden" | "project-only";

export interface SkillRecord {
  readonly name: string;
  readonly source: string;
  readonly scope: SkillScope;
  readonly origin: SkillOrigin;
  readonly precedence: SkillPrecedence;
  readonly version?: string;
  readonly description: string;
  readonly enabled: boolean;
  readonly reloadRequired: boolean;
  readonly manifestDigest?: string;
  readonly contentPreview?: string;
}

export const MAX_SKILL_MANIFEST_BYTES = 256 * 1024;

export function validateSkillInstallSource(
  name: string,
  sourcePath: string,
  sizeBytes: number,
): string | null {
  const trimmedName = name.trim();
  if (!trimmedName || !/^[a-z0-9][a-z0-9._-]{0,63}$/i.test(trimmedName)) {
    return "Skill name must be a valid slug without path separators.";
  }
  const src = sourcePath.trim();
  if (!src) return "Skill source path or archive URI is required.";
  if (src.includes("..") || src.includes("\\") || src.startsWith("/etc") || src.startsWith("/System")) {
    return "Unsafe skill source path rejected (path traversal or restricted system path).";
  }
  if (!Number.isFinite(sizeBytes) || sizeBytes <= 0 || sizeBytes > MAX_SKILL_MANIFEST_BYTES) {
    return `Skill package size must be between 1 byte and ${MAX_SKILL_MANIFEST_BYTES} bytes.`;
  }
  return null;
}

export function resolveEffectiveSkills(
  globalSkills: readonly SkillRecord[],
  projectSkills: readonly SkillRecord[],
): SkillRecord[] {
  const globals = new Map<string, SkillRecord>();
  for (const s of globalSkills) {
    globals.set(s.name, { ...s, scope: "global", precedence: "inherited" });
  }
  const merged = new Map<string, SkillRecord>(globals);
  for (const p of projectSkills) {
    const existsGlobal = globals.has(p.name);
    merged.set(p.name, {
      ...p,
      scope: "project",
      precedence: existsGlobal ? "overridden" : "project-only",
    });
  }
  return Array.from(merged.values());
}

export function sanitizeSkillMarkdownPreview(raw: string): string {
  return raw
    .replace(/<script[\s\S]*?<\/script>/gi, "[blocked script]")
    .replace(/javascript:/gi, "blocked:")
    .slice(0, 2000);
}

interface Props {
  inventory: WorkspaceInventory | null;
  hasSession?: boolean;
  loading: boolean;
  error: string | null;
  canModifyHostConfig?: boolean;
  onRefresh(): void;
}

export function SkillsPanel({
  inventory,
  hasSession = true,
  loading,
  error,
  canModifyHostConfig = true,
  onRefresh,
}: Props) {
  const discoveredSkills = useMemo<SkillRecord[]>(() => {
    if (!inventory) return [];
    return inventory.skills.map((s) => ({
      name: s.name,
      source: s.source,
      scope: s.source.includes("project") ? "project" : "global",
      origin: s.source.includes("managed") ? "managed" : "external",
      precedence: s.source.includes("project") ? "project-only" : "inherited",
      description: `Discovered from ${s.source}`,
      enabled: true,
      reloadRequired: false,
      contentPreview: "Metadata-only preview; raw skill instructions are not executed during inspection.",
    }));
  }, [inventory]);

  const inventoryRows = useMemo(() => resolveEffectiveSkills(
    discoveredSkills.filter(row => row.scope === "global"),
    discoveredSkills.filter(row => row.scope === "project"),
  ), [discoveredSkills]);
  const [skills, setSkills] = useState<SkillRecord[]>([]);
  const [initialized, setInitialized] = useState(false);
  const [rollbackSnapshot, setRollbackSnapshot] = useState<SkillRecord[] | null>(null);
  const effectiveSkills = initialized ? skills : inventoryRows;

  const [search, setSearch] = useState("");
  const [scopeFilter, setScopeFilter] = useState<"all" | SkillScope>("all");
  const [originFilter, setOriginFilter] = useState<"all" | SkillOrigin>("all");
  const [inspectedName, setInspectedName] = useState<string | null>(null);
  const [installOpen, setInstallOpen] = useState(false);
  const [formError, setFormError] = useState<string | null>(null);
  const [auditLog, setAuditLog] = useState<string[]>([]);

  const [skillName, setSkillName] = useState("");
  const [sourcePath, setSourcePath] = useState("local:fixtures/sample-skill.tar.gz");
  const [scope, setScope] = useState<SkillScope>("project");
  const [version, setVersion] = useState("0.1.0");
  const [description, setDescription] = useState("");
  const [sizeBytes, setSizeBytes] = useState("4096");
  const [confirmedProvenance, setConfirmedProvenance] = useState(false);

  const ensureInitialized = (): SkillRecord[] => {
    if (initialized) return skills;
    const base = inventoryRows;
    setSkills(base);
    setInitialized(true);
    return base;
  };

  const recordAudit = (msg: string) => {
    setAuditLog((prev) => [`${new Date().toISOString()} ${msg}`, ...prev.slice(0, 29)]);
  };

  const installSkill = () => {
    if (scope === "global" && !canModifyHostConfig) {
      setFormError("Unauthorized: ordinary users cannot modify global skills.");
      recordAudit(`skill.install.denied scope=global name=${skillName}`);
      return;
    }
    if (!confirmedProvenance) {
      setFormError("Explicit provenance and manifest confirmation is required before installation.");
      return;
    }
    const parsedSize = Number(sizeBytes);
    const err = validateSkillInstallSource(skillName, sourcePath, parsedSize);
    if (err) {
      setFormError(err);
      return;
    }
    const current = ensureInitialized();
    setRollbackSnapshot(current);
    const trimmed = skillName.trim();
    const existsGlobal = current.some((s) => s.name === trimmed && s.scope === "global");
    const nextRecord: SkillRecord = {
      name: trimmed,
      source: sourcePath.trim(),
      scope,
      origin: "managed",
      precedence: scope === "project" ? (existsGlobal ? "overridden" : "project-only") : "inherited",
      version: version.trim() || "0.1.0",
      description: description.trim() || `Managed skill installed from ${sourcePath.trim()}`,
      enabled: true,
      reloadRequired: true,
      contentPreview: sanitizeSkillMarkdownPreview(`# ${trimmed}

Validated fixture skill manifest (${parsedSize} bytes).`),
    };
    const next = [...current.filter((s) => !(s.name === trimmed && s.scope === scope)), nextRecord];
    setSkills(next);
    setInstallOpen(false);
    setFormError(null);
    setConfirmedProvenance(false);
    recordAudit(`skill.installed scope=${scope} name=${trimmed} version=${nextRecord.version}`);
  };

  const toggleEnabled = (sk: SkillRecord) => {
    if (sk.scope === "global" && !canModifyHostConfig) {
      recordAudit(`skill.toggle.denied scope=global name=${sk.name}`);
      return;
    }
    const current = ensureInitialized();
    const nextEnabled = !sk.enabled;
    setSkills(
      current.map((s) =>
        s.name === sk.name && s.scope === sk.scope
          ? { ...s, enabled: nextEnabled, reloadRequired: true }
          : s,
      ),
    );
    recordAudit(`skill.${nextEnabled ? "enabled" : "disabled"} scope=${sk.scope} name=${sk.name}`);
  };

  const uninstallSkill = (sk: SkillRecord) => {
    if (sk.origin === "external") {
      setFormError(`External skill "${sk.name}" is externally maintained; disable it or manage files outside Drift.`);
      return;
    }
    if (sk.scope === "global" && !canModifyHostConfig) {
      recordAudit(`skill.uninstall.denied scope=global name=${sk.name}`);
      return;
    }
    const current = ensureInitialized();
    setRollbackSnapshot(current);
    setSkills(current.filter((s) => !(s.name === sk.name && s.scope === sk.scope)));
    if (inspectedName === sk.name) setInspectedName(null);
    recordAudit(`skill.uninstalled scope=${sk.scope} name=${sk.name}`);
  };

  const rollbackLastChange = () => {
    if (!rollbackSnapshot) return;
    setSkills(rollbackSnapshot);
    setRollbackSnapshot(null);
    recordAudit("skill.rollback applied");
  };

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    return effectiveSkills.filter((s) => {
      if (scopeFilter !== "all" && s.scope !== scopeFilter) return false;
      if (originFilter !== "all" && s.origin !== originFilter) return false;
      if (!q) return true;
      return (
        s.name.toLowerCase().includes(q) ||
        s.source.toLowerCase().includes(q) ||
        s.description.toLowerCase().includes(q)
      );
    });
  }, [effectiveSkills, search, scopeFilter, originFilter]);

  const inspected = useMemo(
    () => effectiveSkills.find((s) => s.name === inspectedName) ?? null,
    [effectiveSkills, inspectedName],
  );

  return (
    <div className="workspace-skills">
      <p className="workspace-warning">Installation and changes are local previews. They do not change files.</p>
      {error && <div className="banner error" role="alert">{error}</div>}
      <p className="workspace-description">
        Installed skills discovered from Drift&apos;s local and plugin search paths. Project overrides take
        precedence over global skills; active sessions may require reload after changes.
      </p>

      <div className="workspace-toolbar">
        <input name="skills-panel-search-skills"
          type="search"
          aria-label="Search skills"
          placeholder="Search skills by name, source, or description"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
        />
        <div className="ws-filter-unit"><div className="workspace-segments" role="group" aria-label="Skill scope filter">
          <strong>Scope</strong>
          {(["all", "global", "project"] as const).map((sc) => (
            <button
              key={sc}
              type="button"
              aria-pressed={scopeFilter === sc}
              onClick={() => setScopeFilter(sc)}
            >
              {(sc[0] ?? "").toUpperCase() + sc.slice(1)}
            </button>
          ))}
        </div></div>
        <div className="ws-filter-unit"><div className="workspace-segments" role="group" aria-label="Skill origin filter">
          <strong>Source</strong>
          {(["all", "managed", "external"] as const).map((orig) => (
            <button
              key={orig}
              type="button"
              aria-pressed={originFilter === orig}
              onClick={() => setOriginFilter(orig)}
            >
              {(orig[0] ?? "").toUpperCase() + orig.slice(1)}
            </button>
          ))}
        </div></div>
        <PageAction preview onClick={() => { setFormError(null); setInstallOpen(true); }}>
          + Install skill
        </PageAction>
        {rollbackSnapshot && (
          <button type="button" className="workspace-soft-action" onClick={rollbackLastChange}>
            Rollback
          </button>
        )}
        <button type="button" className="workspace-soft-action" onClick={onRefresh}>Refresh</button>
      </div>

      {installOpen && (
        <WorkspaceDialog onDismiss={() => setInstallOpen(false)} label="Install skill">
          <h3>Install skill</h3>
          {formError && <div className="banner error" role="alert">{formError}</div>}
          <label>
            Skill slug
            <input name="skills-panel-skill-name" value={skillName} onChange={(e) => setSkillName(e.target.value)} placeholder="fixture-skill" />
          </label>
          <label>
            Source path / archive
            <input name="skills-panel-source-path" value={sourcePath} onChange={(e) => setSourcePath(e.target.value)} />
          </label>
          <label>
            Scope
            <select name="skills-panel-scope" value={scope} onChange={(e) => setScope(e.target.value as SkillScope)}>
              <option value="project">Project</option>
              <option value="global" disabled={!canModifyHostConfig}>Global (host)</option>
            </select>
          </label>
          <label>
            Version
            <input name="skills-panel-version" value={version} onChange={(e) => setVersion(e.target.value)} />
          </label>
          <label>
            Manifest size (bytes)
            <input name="skills-panel-size-bytes" value={sizeBytes} onChange={(e) => setSizeBytes(e.target.value)} />
          </label>
          <label>
            Description
            <input name="skills-panel-description" value={description} onChange={(e) => setDescription(e.target.value)} />
          </label>
          <label>
            <input name="skills-panel-confirmed-provenance"
              type="checkbox"
              checked={confirmedProvenance}
              onChange={(e) => setConfirmedProvenance(e.target.checked)}
            />
            I confirm provenance, manifest integrity, and bounded archive size.
          </label>
          <div className="workspace-toolbar">
            <button type="button" className="workspace-primary" onClick={installSkill}>Install</button>
            <button type="button" className="workspace-soft-action" onClick={() => setInstallOpen(false)}>Cancel</button>
          </div>
        </WorkspaceDialog>
      )}

      {filtered.length === 0 ? (
        <p className="workspace-empty" role="status">
          {loading
            ? "Loading discovered skills…"
            : !inventory && !hasSession
              ? "Open a session to discover available skills."
              : !inventory
                ? "Skill inventory is unavailable from this server."
                : effectiveSkills.length === 0
                  ? "No skills are installed or discovered."
                  : "No skills match the current filter."}
        </p>
      ) : (
        <div className="workspace-list">
          {filtered.map((sk) => (
            <div className="workspace-integration-row" key={`${sk.scope}:${sk.name}`}>
              <div>
                <strong>{sk.name}</strong>
                <small>
                  {sk.source} · {sk.scope} · {sk.origin} · {sk.precedence}
                  {sk.version ? ` · v${sk.version}` : ""} · {sk.enabled ? "enabled" : "disabled"}
                  {sk.reloadRequired ? " · session reload required" : ""}
                </small>
                <small>{sk.description}</small>
              </div>
              <div className="workspace-toolbar">
                <button type="button" className="workspace-soft-action" onClick={() => setInspectedName(sk.name)}>
                  Inspect
                </button>
                <button type="button" className="workspace-soft-action" onClick={() => toggleEnabled(sk)}>
                  {sk.enabled ? "Disable" : "Enable"}
                </button>
                {sk.origin === "managed" && (
                  <button type="button" className="workspace-soft-action" onClick={() => uninstallSkill(sk)}>
                    Uninstall
                  </button>
                )}
              </div>
            </div>
          ))}
        </div>
      )}

      {inspected && (
        <div className="workspace-card" aria-label="Skill inspection">
          <h3>Inspect skill: {inspected.name}</h3>
          <p className="workspace-description">
            Origin: {inspected.origin} · Scope: {inspected.scope} · Precedence: {inspected.precedence}
          </p>
          <pre className="workspace-code-preview">{sanitizeSkillMarkdownPreview(inspected.contentPreview ?? "")}</pre>
        </div>
      )}

      {auditLog.length > 0 && (
        <div className="workspace-section-sub">
          <h4>Skill audit events</h4>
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
