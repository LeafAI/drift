import { describe, expect, test } from "bun:test";
import {
  MAX_SKILL_MANIFEST_BYTES,
  resolveEffectiveSkills,
  sanitizeSkillMarkdownPreview,
  validateSkillInstallSource,
  type SkillRecord,
} from "./SkillsPanel";

describe("SkillsPanel validation, precedence, and safe preview", () => {
  test("rejects traversal paths, invalid slugs, and oversized manifests", () => {
    expect(validateSkillInstallSource("../evil", "fixtures/skill.tar.gz", 1024)).toContain("slug");
    expect(validateSkillInstallSource("good-skill", "../../etc/passwd", 1024)).toContain("traversal");
    expect(validateSkillInstallSource("good-skill", "fixtures/skill.tar.gz", MAX_SKILL_MANIFEST_BYTES + 1)).toContain("bytes");
    expect(validateSkillInstallSource("good-skill", "local:fixtures/skill.tar.gz", 2048)).toBeNull();
  });

  test("resolves project overrides over global skills", () => {
    const globals: SkillRecord[] = [
      { name: "x-com", source: "global", scope: "global", origin: "external", precedence: "inherited", description: "Global X skill", enabled: true, reloadRequired: false },
    ];
    const projects: SkillRecord[] = [
      { name: "x-com", source: "project", scope: "project", origin: "managed", precedence: "project-only", description: "Project override", enabled: true, reloadRequired: true },
    ];
    const merged = resolveEffectiveSkills(globals, projects);
    expect(merged[0]?.precedence).toBe("overridden");
    expect(merged[0]?.origin).toBe("managed");
  });

  test("strips script tags and javascript URIs from previews", () => {
    const safe = sanitizeSkillMarkdownPreview("<script>alert(1)</script>[click](javascript:evil())");
    expect(safe).not.toContain("<script>");
    expect(safe).not.toContain("javascript:");
  });
});
