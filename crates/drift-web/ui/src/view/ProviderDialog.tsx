import { useEffect, useState } from "react";
import type { ProviderListResult } from "../acp/client";
import type { NewProviderInput } from "../store/controller";
import { t } from "../strings";

interface Props {
  mode: "switch" | "create";
  providers: ProviderListResult | null;
  busy?: boolean;
  onSubmit(input: NewProviderInput): Promise<boolean | void> | boolean | void;
  onClose(): void;
}

const PROVIDER_TYPES = [
  "openai",
  "anthropic",
  "deepseek",
  "openrouter",
  "zhipu",
  "agnes",
] as const;

export function ProviderDialog({ mode, providers, busy, onSubmit, onClose }: Props) {
  const configured = providers?.providers ?? [];
  const [tab, setTab] = useState<"configured" | "custom">(configured.length > 0 ? "configured" : "custom");
  const [selectedName, setSelectedName] = useState<string>(
    configured.find((p) => p.isDefault)?.name ?? configured[0]?.name ?? "",
  );
  const [modelOverride, setModelOverride] = useState("");
  const [providerType, setProviderType] = useState<string>("openai");
  const [customModel, setCustomModel] = useState("");
  const [apiKey, setApiKey] = useState("");
  const [baseUrl, setBaseUrl] = useState("");
  const [authType, setAuthType] = useState<"" | "api-key" | "bearer">("");
  const [submitting, setSubmitting] = useState(false);
  const [submitFailed, setSubmitFailed] = useState(false);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !submitting) onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose, submitting]);

  const canSubmit =
    !submitting &&
    !busy &&
    (tab === "configured"
      ? selectedName.trim().length > 0
      : providerType.trim().length > 0 && customModel.trim().length > 0 && apiKey.trim().length > 0);

  async function handleSubmit(e: React.FormEvent) {
    e.preventDefault();
    if (!canSubmit) return;
    setSubmitting(true);
    setSubmitFailed(false);
    try {
      let success: boolean | void;
      if (tab === "configured") {
        const trimmedModel = modelOverride.trim();
        success = await onSubmit({
          providerName: selectedName,
          ...(trimmedModel ? { model: trimmedModel } : {}),
        });
      } else {
        const trimmedUrl = baseUrl.trim();
        success = await onSubmit({
          providerType,
          model: customModel.trim(),
          apiKey: apiKey.trim(),
          ...(authType ? { authType } : {}),
          ...(trimmedUrl ? { baseUrl: trimmedUrl } : {}),
        });
      }
      if (success === false) setSubmitFailed(true);
      else onClose();
    } catch {
      setSubmitFailed(true);
    } finally {
      setSubmitting(false);
    }
  }

  return (
    <div className="scrim" role="presentation" onClick={(e) => { if (e.target === e.currentTarget && !submitting) onClose(); }}>
      <div className="dialog provider-dialog" role="dialog" aria-modal="true" aria-labelledby="provider-dialog-title">
        <header>
          <h2 id="provider-dialog-title">{mode === "create" ? t.newWithProviderTitle : t.providerTitle}</h2>
        </header>

        <div className="provider-tabs" role="tablist">
          <button
            type="button"
            role="tab"
            aria-selected={tab === "configured"}
            className={tab === "configured" ? "active" : undefined}
            onClick={() => setTab("configured")}
            disabled={configured.length === 0}
          >
            {t.configuredTab} ({configured.length})
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === "custom"}
            className={tab === "custom" ? "active" : undefined}
            onClick={() => setTab("custom")}
          >
            {t.customTab}
          </button>
        </div>

        <form onSubmit={(e) => void handleSubmit(e)} className="provider-form">
          {tab === "configured" ? (
            configured.length === 0 ? (
              <p className="hint">{t.noConfiguredProviders}</p>
            ) : (
              <>
                <label className="field">
                  <span>{t.providerNameLabel}</span>
                  <select name="provider-dialog-selected-name" value={selectedName} onChange={(e) => setSelectedName(e.target.value)}>
                    {configured.map((p) => (
                      <option key={p.name} value={p.name}>
                        {p.name} ({p.providerType} · {p.model}){p.isDefault ? " [default]" : ""}
                      </option>
                    ))}
                  </select>
                </label>
                <label className="field">
                  <span>{t.modelLabel}</span>
                  <input name="provider-dialog-model-override"
                    type="text"
                    value={modelOverride}
                    onChange={(e) => setModelOverride(e.target.value)}
                    placeholder={t.modelOverridePlaceholder}
                  />
                </label>
              </>
            )
          ) : (
            <>
              <label className="field">
                <span>{t.providerTypeLabel}</span>
                <select name="provider-dialog-provider-type" value={providerType} onChange={(e) => setProviderType(e.target.value)}>
                  {PROVIDER_TYPES.map((pt) => (
                    <option key={pt} value={pt}>{pt}</option>
                  ))}
                </select>
              </label>
              <label className="field">
                <span>{t.modelLabel}</span>
                <input name="provider-dialog-custom-model"
                  type="text"
                  value={customModel}
                  onChange={(e) => setCustomModel(e.target.value)}
                  placeholder="e.g. gpt-4o, claude-sonnet-4-6, deepseek-chat"
                  required
                />
              </label>
              <label className="field">
                <span>{t.apiKeyLabel}</span>
                <input name="provider-dialog-api-key"
                  type="password"
                  value={apiKey}
                  onChange={(e) => setApiKey(e.target.value)}
                  placeholder="sk-..."
                  required
                />
              </label>
              <label className="field">
                <span>{t.baseUrlLabel}</span>
                <input name="provider-dialog-base-url"
                  type="url"
                  value={baseUrl}
                  onChange={(e) => setBaseUrl(e.target.value)}
                  placeholder="https://api.example.com/v1"
                />
              </label>
              <label className="field">
                <span>{t.authTypeLabel}</span>
                <select name="provider-dialog-auth-type" value={authType} onChange={(e) => setAuthType(e.target.value as "" | "api-key" | "bearer")}>
                  <option value="">Auto</option>
                  <option value="api-key">api-key (x-api-key)</option>
                  <option value="bearer">bearer (Authorization)</option>
                </select>
              </label>
            </>
          )}

          {submitFailed && <p className="project-folder-error" role="alert">Could not apply the provider. The session was not completed; check the server error and try again.</p>}
          <div className="actions">
            <button type="button" onClick={onClose} disabled={submitting}>{t.cancel}</button>
            <button type="submit" className="primary" disabled={!canSubmit}>
              {mode === "create" ? t.createSession : t.applyProvider}
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}
