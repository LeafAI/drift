import { PageAction } from "./WorkspaceUI";
import { useState } from "react";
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

export function ProvidersModelsPanel({ providers, hasActiveSession, onOpenProviderDialog }: Props) {
  const [search, setSearch] = useState("");
  const query = search.trim().toLowerCase();
  const filtered = providers?.providers.filter(p =>
    [p.name, p.model, p.providerType].some(text => text.toLowerCase().includes(query)));
  return <div className="workspace-providers">
    <div className="workspace-toolbar">
      <input name="providers-models-panel-search-providers-and-models" type="search" aria-label="Search providers and models" placeholder="Search provider, type, or model"
        value={search} onChange={e => setSearch(e.target.value)} />
      <PageAction onClick={onOpenProviderDialog}>
        {hasActiveSession ? "Switch session provider" : "Create session with provider"}
      </PageAction>
    </div>
    <p className="workspace-description">Configured providers are listed below. Connection and authentication health are unverified because the server does not report them.</p>
    {!filtered ? <p className="workspace-empty" role="status">Provider inventory unavailable.</p> :
      !filtered.length ? <p className="workspace-empty" role="status">No matching providers.</p> :
      <section className="workspace-section" aria-label="Configured providers">
        <h3>Configured providers ({filtered.length})</h3>
        <div className="workspace-provider-list">
          {filtered.map(rec => <div className="workspace-provider-row" key={rec.name}>
            <span className="workspace-provider-symbol" aria-hidden>◈</span>
            <div><strong>{rec.name}</strong><small>{rec.providerType} · {rec.model} · Status: unverified</small></div>
            {rec.isDefault && <span className="workspace-label">Default</span>}
          </div>)}
        </div>
      </section>}
  </div>;
}
