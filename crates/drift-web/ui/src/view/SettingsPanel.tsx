import { PageAction } from "./WorkspaceUI";
import { NotificationSoundSetting } from "./NotificationSoundSetting";
import { useMemo, useState } from "react";
import type { SessionSummary } from "../acp/types";
import type { ThemePreference } from "../lib/theme";

export type SettingsScope = "browser" | "owner" | "admin";

export interface SettingsDraft {
  readonly theme: ThemePreference;
  readonly speechEnabled: boolean;
  readonly enterToSend: boolean;
  readonly compactTranscript: boolean;
  readonly defaultThinkingEffort: "low" | "medium" | "high" | "max";
  readonly projectDefaultProvider: string;
  readonly projectDefaultModel: string;
  readonly explicitApprovalRequired: boolean;
  readonly sessionIdleTimeoutSec: number;
  readonly serverBindHost: string;
  readonly revision: number;
}

export const DEFAULT_SETTINGS: SettingsDraft = {
  theme: "system",
  speechEnabled: false,
  enterToSend: true,
  compactTranscript: false,
  defaultThinkingEffort: "medium",
  projectDefaultProvider: "",
  projectDefaultModel: "",
  explicitApprovalRequired: true,
  sessionIdleTimeoutSec: 900,
  serverBindHost: "127.0.0.1",
  revision: 1,
};

export function validateSettingsDraft(
  draft: SettingsDraft,
  isAdmin: boolean,
): Record<string, string> {
  const errors: Record<string, string> = {};
  if (!Number.isInteger(draft.sessionIdleTimeoutSec) || draft.sessionIdleTimeoutSec < 30 || draft.sessionIdleTimeoutSec > 86400) {
    errors.sessionIdleTimeoutSec = "Idle timeout must be between 30 and 86400 seconds.";
  }
  if (!draft.explicitApprovalRequired) {
    errors.explicitApprovalRequired = "Explicit approval cannot be silently disabled.";
  }
  if (!draft.serverBindHost.trim()) {
    errors.serverBindHost = "Server bind host is required.";
  }
  if (!isAdmin && draft.serverBindHost.trim() !== "127.0.0.1") {
    errors.admin = "Administrator privileges are required to modify host-wide server settings.";
  }
  return errors;
}

export function applySettingsSave(
  current: SettingsDraft,
  incoming: SettingsDraft,
  expectedRevision: number,
  isAdmin: boolean,
): { ok: true; next: SettingsDraft; restartRequired: boolean } | { ok: false; conflict: boolean; errors: Record<string, string> } {
  if (expectedRevision !== current.revision) {
    return {
      ok: false,
      conflict: true,
      errors: { revision: `Revision conflict: server is at r${current.revision}, draft was based on r${expectedRevision}.` },
    };
  }
  const errors = validateSettingsDraft(incoming, isAdmin);
  if (Object.keys(errors).length > 0) {
    return { ok: false, conflict: false, errors };
  }
  const restartRequired = incoming.serverBindHost.trim() !== current.serverBindHost.trim();
  return {
    ok: true,
    next: { ...incoming, revision: current.revision + 1 },
    restartRequired,
  };
}

interface Props {
  defaults?: React.ReactNode;
  theme: ThemePreference;
  onThemeChange(value: ThemePreference): void;
  speechSupported: boolean;
  speechEnabled: boolean;
  onSpeechChange(enabled: boolean): void;
  currentSession: { id: string; title: string; busy: boolean; modes: { current: string; available: readonly { id: string; name: string }[] } | null } | null | undefined;
  onSetMode(sessionId: string, modeId: string): void;
  isAdmin?: boolean;
}

export function SettingsPanel({
  theme,
  onThemeChange,
  speechSupported,
  speechEnabled,
  onSpeechChange,
  defaults,
  currentSession,
  onSetMode,
  isAdmin = false,
}: Props) {
  const [serverState, setServerState] = useState<SettingsDraft>({
    ...DEFAULT_SETTINGS,
    theme,
    speechEnabled,
  });
  const [draft, setDraft] = useState<SettingsDraft>({
    ...DEFAULT_SETTINGS,
    theme,
    speechEnabled,
  });
  const [fieldErrors, setFieldErrors] = useState<Record<string, string>>({});
  const [statusNote, setStatusNote] = useState<string | null>(null);
  const [restartRequired, setRestartRequired] = useState(false);

  const isDirty = useMemo(
    () => JSON.stringify({ ...draft, revision: 0 }) !== JSON.stringify({ ...serverState, revision: 0 }),
    [draft, serverState],
  );
  const liveErrors = useMemo(() => validateSettingsDraft(draft, isAdmin), [draft, isAdmin]);
  const isValid = Object.keys(liveErrors).length === 0;
  const isWritable = !liveErrors.admin;

  const save = () => {
    const res = applySettingsSave(serverState, draft, draft.revision, isAdmin);
    if (!res.ok) {
      setFieldErrors(res.errors);
      setStatusNote(res.conflict ? "Reload latest revision before saving to avoid overwriting concurrent edits." : "Fix validation errors before saving.");
      return;
    }
    setServerState(res.next);
    setDraft(res.next);
    setFieldErrors({});
    setRestartRequired(res.restartRequired);
    onThemeChange(res.next.theme);
    onSpeechChange(res.next.speechEnabled);
    setStatusNote(
      res.restartRequired
        ? `Applied local revision r${res.next.revision}. Host bind changes require a manual service restart.`
        : `Applied local revision r${res.next.revision} (owner and host edits are previews).`,
    );
  };

  const resetDefaults = () => {
    const reset: SettingsDraft = {
      ...DEFAULT_SETTINGS,
      revision: serverState.revision,
    };
    setDraft(reset);
    setFieldErrors({});
    setStatusNote("Reset draft to defaults; click Save changes to persist.");
  };

  const reloadLatest = () => {
    setDraft(serverState);
    setFieldErrors({});
    setStatusNote(`Reloaded server state at revision r${serverState.revision}.`);
  };

  return (
    <div className="workspace-settings">
      <p className="workspace-description">
        Browser preferences apply locally. Owner and host fields are previews. Use Configure project to save project defaults.
      </p>

      {statusNote && <div className="workspace-description" role="status">{statusNote}</div>}
      {restartRequired && (
        <div className="workspace-warning" role="status">
          Restart required: administrator host bind changes do not take effect until the Drift service is manually restarted.
        </div>
      )}
      {(fieldErrors.revision || fieldErrors.admin) && (
        <div className="banner error" role="alert">{fieldErrors.revision ?? fieldErrors.admin}</div>
      )}

      <div className="workspace-toolbar">
        <span>Revision: r{serverState.revision}</span>
        {isDirty && <span className="workspace-label">Unsaved changes</span>}
        <PageAction disabled={!isDirty || !isValid || !isWritable} onClick={save}>Save changes</PageAction>
        <button type="button" className="workspace-soft-action" onClick={reloadLatest}>Reload</button>
        <button type="button" className="workspace-soft-action" onClick={resetDefaults}>Reset defaults</button>
      </div>

      <section className="workspace-section" aria-label="Appearance (browser-local)">
        <h3>Appearance &amp; interaction <span className="workspace-scope-badge">Browser-local</span></h3>
        <div className="workspace-segments" role="group" aria-label="Theme preference">
          {(["system", "light", "dark"] as const).map((v) => (
            <button
              key={v}
              type="button"
              aria-pressed={draft.theme === v}
              onClick={() => setDraft((d) => ({ ...d, theme: v }))}
            >
              {v.charAt(0).toUpperCase() + v.slice(1)}
            </button>
          ))}
        </div>
        <NotificationSoundSetting />
        <label className="workspace-setting-row">
          <span>Speak assistant responses</span>
          <input name="settings-panel-draft-speech-enabled"
            type="checkbox"
            disabled={!speechSupported}
            checked={draft.speechEnabled}
            onChange={(e) => setDraft((d) => ({ ...d, speechEnabled: e.target.checked }))}
          />
        </label>
        <label className="workspace-setting-row">
          <span>Enter to send composer drafts</span>
          <input name="settings-panel-draft-enter-to-send"
            type="checkbox"
            checked={draft.enterToSend}
            onChange={(e) => setDraft((d) => ({ ...d, enterToSend: e.target.checked }))}
          />
        </label>
        <label className="workspace-setting-row">
          <span>Compact transcript density</span>
          <input name="settings-panel-draft-compact-transcript"
            type="checkbox"
            checked={draft.compactTranscript}
            onChange={(e) => setDraft((d) => ({ ...d, compactTranscript: e.target.checked }))}
          />
        </label>
      </section>

      <section className="workspace-section" aria-label="Session and project defaults (owner-scoped)">
        <h3>Session and project defaults <span className="workspace-scope-badge">Owner-scoped · preview</span></h3>
        <label className="workspace-setting-row">
          <span>Default thinking effort</span>
          <select name="settings-panel-draft-default-thinking-effort"
            value={draft.defaultThinkingEffort}
            onChange={(e) => setDraft((d) => ({ ...d, defaultThinkingEffort: e.target.value as SettingsDraft["defaultThinkingEffort"] }))}
          >
            <option value="low">low</option>
            <option value="medium">medium</option>
            <option value="high">high</option>
            <option value="max">max</option>
          </select>
        </label>
        <label className="workspace-setting-row">
          <span>Session idle timeout (seconds)</span>
          <input name="settings-panel-draft-session-idle-timeout-sec"
            type="number"
            value={draft.sessionIdleTimeoutSec}
            onChange={(e) => setDraft((d) => ({ ...d, sessionIdleTimeoutSec: Number(e.target.value) }))}
          />
        </label>
        {fieldErrors.sessionIdleTimeoutSec && (
          <div className="banner error" role="alert">{fieldErrors.sessionIdleTimeoutSec}</div>
        )}
        {defaults}
      </section>

      <section className="workspace-section" aria-label="Permissions">
        <h3>Permissions</h3>
        <p className="workspace-description">
          Permission mode is set per session. Approval requests remain explicit and cannot be silently weakened.
        </p>
        <label className="workspace-setting-row">
          <span>Require explicit approval for privileged actions</span>
          <input name="settings-panel-draft-explicit-approval-required"
            type="checkbox"
            checked={draft.explicitApprovalRequired}
            onChange={(e) => setDraft((d) => ({ ...d, explicitApprovalRequired: e.target.checked }))}
          />
        </label>
        {fieldErrors.explicitApprovalRequired && (
          <div className="banner error" role="alert">{fieldErrors.explicitApprovalRequired}</div>
        )}
        {currentSession?.modes ? (
          <label className="workspace-setting-row">
            <span>{currentSession.title}</span>
            <select name="settings-panel-selected-session-permission-mode"
              aria-label="Selected session permission mode"
              value={currentSession.modes.current}
              disabled={currentSession.busy}
              onChange={(e) => onSetMode(currentSession.id, e.target.value)}
            >
              {currentSession.modes.available.map((m) => (
                <option key={m.id} value={m.id}>{m.name}</option>
              ))}
            </select>
          </label>
        ) : (
          <p className="workspace-empty">Open a session with available permission modes to change its setting.</p>
        )}
      </section>

      <section className="workspace-section" aria-label="Administrator server settings">
        <h3>Administrator server settings <span className="workspace-scope-badge">Host-wide · restart required</span></h3>
        <label className="workspace-setting-row">
          <span>Server bind host (restart required)</span>
          <input name="settings-panel-server-bind-host"
            disabled={!isAdmin}
            aria-label="Server bind host" value={draft.serverBindHost}
            onChange={(e) => setDraft((d) => ({ ...d, serverBindHost: e.target.value }))}
          />
        </label>
        {fieldErrors.serverBindHost && (
          <div className="banner error" role="alert">{fieldErrors.serverBindHost}</div>
        )}
      </section>
    </div>
  );
}
