import { describe, expect, test } from "bun:test";
import { applySettingsSave, DEFAULT_SETTINGS, validateSettingsDraft } from "./SettingsPanel";

describe("SettingsPanel validation, revisions, and admin guards", () => {
  test("rejects disabling explicit approvals and non-admin host edits", () => {
    const errs = validateSettingsDraft(
      { ...DEFAULT_SETTINGS, explicitApprovalRequired: false, serverBindHost: "0.0.0.0" },
      false,
    );
    expect(errs.explicitApprovalRequired).toBeDefined();
    expect(errs.admin).toBeDefined();
  });

  test("detects revision conflicts and flags restart-required bind changes", () => {
    const conflict = applySettingsSave(
      DEFAULT_SETTINGS,
      { ...DEFAULT_SETTINGS, compactTranscript: true },
      99,
      true,
    );
    expect(conflict.ok).toBe(false);
    if (!conflict.ok) expect(conflict.conflict).toBe(true);

    const saved = applySettingsSave(
      DEFAULT_SETTINGS,
      { ...DEFAULT_SETTINGS, serverBindHost: "0.0.0.0" },
      1,
      true,
    );
    expect(saved.ok).toBe(true);
    if (saved.ok) {
      expect(saved.restartRequired).toBe(true);
      expect(saved.next.revision).toBe(2);
    }
  });
});
