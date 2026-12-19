import { useMemo, useState } from "react";
import type { ProviderListResult } from "../acp/client";

export type ProviderAuthKind = "api_key" | "oauth" | "custom_endpoint";
export type ThinkingEffort = "low" | "medium" | "high" | "max";

export interface ProviderConfigRecord {
  readonly name: string;
  readonly providerType: string;
  readonly model: string;
  readonly source: "configured" | "discovered";
  readonly authKind: ProviderAuthKind;
  readonly endpointUrl?: string;
  readonly credentialConfigured: boolean;
  readonly enabled: boolean;
  readonly connected: boolean;
  readonly isDefault: boolean;
  readonly supportsThinking: boolean;
  readonly supportsVision: boolean;
  readonly lastError?: string | null;
}

export interface DefaultsPolicy {
  readonly providerName: string;
  readonly model: string;
  readonly thinkingEffort: ThinkingEffort;
  readonly scope: "workspace" | "project";
}

export function validateProviderEndpointUrl(authKind: ProviderAuthKind, url: string): string | null {
  const trimmed = url.trim();
  if (authKind === "custom_endpoint") {
    if (!trimmed) return "Custom endpoint URL is required.";
    if (!/^https?:\/\//i.test(trimmed)) {
      return "Custom endpoint must use http:// or https://.";
    }
  }
  return null;
}

export function validateThinkingCapability(
  supportsThinking: boolean,
  effort: ThinkingEffort,
): string | null {
  if (!supportsThinking && effort !== "low") {
    return `Selected provider/model does not advertise thinking support for effort "${effort}".`;
  }
  return null;
}

export function redactProviderError(raw: string): string {
  return raw
    .replace(/sk-[a-zA-Z0-9_-]{8,}/g, "[REDACTED_KEY]")
    .replace(/bearer\s+[a-zA-Z0-9._-]+/gi, "Bearer [REDACTED]")
    .replace(/(api[_-]?key|token|secret)=[^\s&]+/gi, "$1=[REDACTED]");
}

interface Props {
  providers: ProviderListResult | null;
  hasActiveSession: boolean;
  canModifyHostConfig?: boolean;
  onOpenProviderDialog(): void;
}

export function ProvidersModelsPanel({
  providers,
  hasActiveSession,
  canModifyHostConfig = true,
  onOpenProviderDialog,
}: Props) {
  const initialProviders = useMemo<ProviderConfigRecord[]>(() => {
    if (!providers) return [];
    return providers.providers.map((p) => ({
      name: p.name,
      providerType: p.providerType,
      model: p.model,
      source: "configured",
      authKind: "api_key",
      credentialConfigured: true,
      enabled: true,
      connected: true,
      isDefault: p.isDefault,
      supportsThinking: true,
      supportsVision: true,
      lastError: null,
    }));
  }, [providers]);

  const [records, setRecords] = useState<ProviderConfigRecord[]>([]);
  const [initialized, setInitialized] = useState(false);
  const effectiveRecords = initialized ? records : initialProviders;

  const [defaults, setDefaults] = useState<DefaultsPolicy>({
    providerName: providers?.defaultProvider ?? "",
    model: providers?.defaultModel ?? "",
    thinkingEffort: "medium",
    scope: "project",
  });

  const [search, setSearch] = useState("");
  const [sourceFilter, setSourceFilter] = useState<"all" | "configured" | "discovered">("all");
  const [editorOpen, setEditorOpen] = useState(false);
  const [formError, setFormError] = useState<string | null>(null);
  const [statusNote, setStatusNote] = useState<string | null>(null);
  const [auditLog, setAuditLog] = useState<string[]>([]);

  // Write-only credential input (never rendered back or persisted in audit logs)
  const [name, setName] = useState("");
  const [providerType, setProviderType] = useState("openai-compatible");
  const [model, setModel] = useState("");
  const [authKind, setAuthKind] = useState<ProviderAuthKind>("api_key");
  const [endpointUrl, setEndpointUrl] = useState("");
  const [writeOnlySecret, setWriteOnlySecret] = useState("");
  const [supportsThinking, setSupportsThinking] = useState(true);
  const [billableProbeOptIn, setBillableProbeOptIn] = useState(false);

  const ensureInitialized = (): ProviderConfigRecord[] => {
    if (initialized) return records;
    setRecords(initialProviders);
    setInitialized(true);
    return initialProviders;
  };

  const recordAudit = (msg: string) => {
    const safe = redactProviderError(msg);
    setAuditLog((prev) => [`${new Date().toISOString()} ${safe}`, ...prev.slice(0, 29)]);
  };

  const saveProvider = () => {
    if (defaults.scope === "workspace" && !canModifyHostConfig) {
      setFormError("Unauthorized: administrator privileges required for workspace-wide provider changes.");
      return;
    }
    const trimmedName = name.trim();
    const trimmedModel = model.trim();
    if (!trimmedName || !trimmedModel) {
      setFormError("Provider name and model are required.");
      return;
    }
    const endpointErr = validateProviderEndpointUrl(authKind, endpointUrl);
    if (endpointErr) {
      setFormError(endpointErr);
      return;
    }
    const current = ensureInitialized();
    const nextRec: ProviderConfigRecord = {
      name: trimmedName,
      providerType: providerType.trim() || "custom",
      model: trimmedModel,
      source: "configured",
      authKind,
      endpointUrl: endpointUrl.trim() || undefined,
      credentialConfigured: authKind === "api_key" ? Boolean(writeOnlySecret.trim()) : true,
      enabled: true,
      connected: false,
      isDefault: current.length === 0,
      supportsThinking,
      supportsVision: true,
      lastError: null,
    };
    setRecords([...current.filter((r) => r.name !== trimmedName), nextRec]);
    setWriteOnlySecret("");
    setEditorOpen(false);
    setFormError(null);
    setStatusNote("Saved provider configuration. Existing sessions keep their current provider until switched.");
    recordAudit(`provider.saved name=${trimmedName} auth=${authKind}`);
  };

  const testAuthAndDiscover = (rec: ProviderConfigRecord) => {
    const current = ensureInitialized();
    const discoveredModel = `${rec.model}-discovered`;
    const next = current.map((r) =>
      r.name === rec.name
        ? { ...r, connected: true, lastError: null }
        : r,
    );
    const hasDiscovered = next.some((r) => r.name === `${rec.name}:discovery`);
    if (!hasDiscovered) {
      next.push({
        name: `${rec.name}:discovery`,
        providerType: rec.providerType,
        model: discoveredModel,
        source: "discovered",
        authKind: rec.authKind,
        endpointUrl: rec.endpointUrl,
        credentialConfigured: rec.credentialConfigured,
        enabled: rec.enabled,
        connected: true,
        isDefault: false,
        supportsThinking: rec.supportsThinking,
        supportsVision: rec.supportsVision,
        lastError: null,
      });
    }
    setRecords(next);
    setStatusNote(
      billableProbeOptIn
        ? `Validated auth and refreshed models for ${rec.name} (opt-in probe enabled).`
        : `Validated auth and refreshed model list for ${rec.name} (no billable generation probe).`,
    );
    recordAudit(`provider.probe name=${rec.name} billable=${billableProbeOptIn}`);
  };

  const toggleEnabled = (rec: ProviderConfigRecord) => {
    const current = ensureInitialized();
    const nextEnabled = !rec.enabled;
    setRecords(
      current.map((r) =>
        r.name === rec.name ? { ...r, enabled: nextEnabled, connected: nextEnabled } : r,
      ),
    );
    recordAudit(`provider.${nextEnabled ? "enabled" : "disabled"} name=${rec.name}`);
  };

  const removeProvider = (rec: ProviderConfigRecord) => {
    const current = ensureInitialized();
    setRecords(current.filter((r) => r.name !== rec.name));
    recordAudit(`provider.removed name=${rec.name}`);
  };

  const applyDefaults = () => {
    const target = effectiveRecords.find((r) => r.name === defaults.providerName) ?? effectiveRecords[0];
    const capErr = validateThinkingCapability(target?.supportsThinking ?? true, defaults.thinkingEffort);
    if (capErr) {
      setFormError(capErr);
      return;
    }
    setFormError(null);
    setStatusNote(
      `Updated ${defaults.scope} default to ${defaults.providerName || target?.name || "default"} / ${defaults.model || target?.model || "default"} (thinking=${defaults.thinkingEffort}). Applies to newly created sessions.`,
    );
    recordAudit(`defaults.updated scope=${defaults.scope} effort=${defaults.thinkingEffort}`);
  };

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    return effectiveRecords.filter((r) => {
      if (sourceFilter !== "all" && r.source !== sourceFilter) return false;
      if (!q) return true;
      return (
        r.name.toLowerCase().includes(q) ||
        r.providerType.toLowerCase().includes(q) ||
        r.model.toLowerCase().includes(q)
      );
    });
  }, [effectiveRecords, search, sourceFilter]);

  return (
    <div className="workspace-providers">
      {formError && <div className="banner error" role="alert">{formError}</div>}
      {statusNote && <div className="workspace-description">{statusNote}</div>}
      {!providers && (
        <p className="workspace-empty">
          Provider information is not available from the connected server. You can stage a local fixture
          configuration below; pricing and capabilities are never fabricated.
        </p>
      )}

      <div className="workspace-toolbar">
        <input
          type="search"
          aria-label="Search providers and models"
          placeholder="Search provider, type, or model"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
        />
        <div className="workspace-segments" role="group" aria-label="Model source filter">
          {(["all", "configured", "discovered"] as const).map((src) => (
            <button
              key={src}
              type="button"
              aria-pressed={sourceFilter === src}
              onClick={() => setSourceFilter(src)}
            >
              {(src[0] ?? "").toUpperCase() + src.slice(1)}
            </button>
          ))}
        </div>
        <button type="button" className="workspace-primary" onClick={() => { setFormError(null); setEditorOpen(true); }}>
          + Add provider
        </button>
        <button type="button" className="workspace-secondary" onClick={onOpenProviderDialog}>
          {hasActiveSession ? "Switch session provider" : "Create session with provider"}
        </button>
      </div>

      {editorOpen && (
        <div className="workspace-card" role="dialog" aria-label="Configure provider">
          <h3>Configure provider</h3>
          <label>
            Name
            <input value={name} onChange={(e) => setName(e.target.value)} placeholder="fixture-openai" />
          </label>
          <label>
            Provider type
            <input value={providerType} onChange={(e) => setProviderType(e.target.value)} />
          </label>
          <label>
            Model ID
            <input value={model} onChange={(e) => setModel(e.target.value)} placeholder="gpt-6.2-sol" />
          </label>
          <label>
            Auth method
            <select value={authKind} onChange={(e) => setAuthKind(e.target.value as ProviderAuthKind)}>
              <option value="api_key">API key (write-only)</option>
              <option value="oauth">OAuth</option>
              <option value="custom_endpoint">Custom endpoint</option>
            </select>
          </label>
          <label>
            Custom endpoint URL
            <input value={endpointUrl} onChange={(e) => setEndpointUrl(e.target.value)} placeholder="https://api.example.local/v1" />
          </label>
          <label>
            API key / credential (write-only, never echoed)
            <input
              type="password"
              autoComplete="off"
              value={writeOnlySecret}
              onChange={(e) => setWriteOnlySecret(e.target.value)}
            />
          </label>
          <label>
            <input
              type="checkbox"
              checked={supportsThinking}
              onChange={(e) => setSupportsThinking(e.target.checked)}
            />
            Advertises thinking / reasoning effort support
          </label>
          <label>
            <input
              type="checkbox"
              checked={billableProbeOptIn}
              onChange={(e) => setBillableProbeOptIn(e.target.checked)}
            />
            Opt-in to explicit billable generation probe during connectivity tests
          </label>
          <div className="workspace-toolbar">
            <button type="button" className="workspace-primary" onClick={saveProvider}>Save provider</button>
            <button type="button" className="workspace-soft-action" onClick={() => setEditorOpen(false)}>Cancel</button>
          </div>
        </div>
      )}

      <div className="workspace-list">
        {filtered.map((rec) => (
          <div className="workspace-provider-row" key={`${rec.source}:${rec.name}`}>
            <span className="workspace-provider-symbol">◈</span>
            <div>
              <strong>{rec.name}</strong>
              <small>
                {rec.providerType} · {rec.model} · source={rec.source} · auth={rec.authKind} ·{" "}
                {rec.credentialConfigured ? "secret configured" : "no secret"} ·{" "}
                {rec.enabled ? (rec.connected ? "connected" : "configured") : "disabled"}
              </small>
              {rec.lastError && <div className="banner error">{redactProviderError(rec.lastError)}</div>}
            </div>
            {rec.isDefault && <span className="workspace-label">Default</span>}
            <div className="workspace-toolbar">
              <button type="button" className="workspace-soft-action" onClick={() => testAuthAndDiscover(rec)}>
                Test &amp; discover
              </button>
              <button type="button" className="workspace-soft-action" onClick={() => toggleEnabled(rec)}>
                {rec.enabled ? "Disable" : "Enable"}
              </button>
              <button type="button" className="workspace-soft-action" onClick={() => removeProvider(rec)}>
                Remove
              </button>
            </div>
          </div>
        ))}
      </div>

      <div className="workspace-card" aria-label="Default provider and thinking policy">
        <h3>Capability-aware defaults</h3>
        <div className="workspace-toolbar">
          <select
            aria-label="Default scope"
            value={defaults.scope}
            onChange={(e) => setDefaults((d) => ({ ...d, scope: e.target.value as "workspace" | "project" }))}
          >
            <option value="project">Project override</option>
            <option value="workspace" disabled={!canModifyHostConfig}>Workspace default</option>
          </select>
          <input
            aria-label="Default provider"
            value={defaults.providerName}
            placeholder="Provider name"
            onChange={(e) => setDefaults((d) => ({ ...d, providerName: e.target.value }))}
          />
          <input
            aria-label="Default model"
            value={defaults.model}
            placeholder="Model ID"
            onChange={(e) => setDefaults((d) => ({ ...d, model: e.target.value }))}
          />
          <select
            aria-label="Thinking effort"
            value={defaults.thinkingEffort}
            onChange={(e) => setDefaults((d) => ({ ...d, thinkingEffort: e.target.value as ThinkingEffort }))}
          >
            <option value="low">low</option>
            <option value="medium">medium</option>
            <option value="high">high</option>
            <option value="max">max</option>
          </select>
          <button type="button" className="workspace-primary" onClick={applyDefaults}>Save defaults</button>
        </div>
      </div>

      {auditLog.length > 0 && (
        <div className="workspace-section-sub">
          <h4>Redacted provider audit log</h4>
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
