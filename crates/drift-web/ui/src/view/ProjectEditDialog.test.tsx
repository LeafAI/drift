import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { formatProjectEditError, ProjectEditDialog, validateProjectEdit } from "./ProjectEditDialog";

const sample = {
  id: "proj-abc", owner: "alice", canonicalDir: "/srv/alpha", name: "Alpha",
  description: "Primary service", createdAt: "2026-12-19T00:00:00Z",
  updatedAt: "2026-12-19T00:00:00Z", archived: false, revision: 2,
};

describe("ProjectEditDialog", () => {
  test("renders stable id, immutable directory, editable fields, and actions", () => {
    const noop = () => {};
    const submit = async () => sample;
    const html = renderToStaticMarkup(
      <ProjectEditDialog project={sample} onClose={noop} onSubmit={submit} />,
    );
    expect(html).toContain("Edit project");
    expect(html).toContain("proj-abc");
    expect(html).toContain("rev 2");
    expect(html).toContain("/srv/alpha");
    expect(html).toContain("immutable");
    expect(html).toContain("Save changes");
    expect(html).toContain("Cancel");
  });

  test("validates display name whitespace, control characters, and lengths", () => {
    expect(validateProjectEdit("   ", "")).toBe("Display name is required.");
    expect(validateProjectEdit("a".repeat(121), "")).toContain("at most 120");
    expect(validateProjectEdit("bad\nname", "")).toContain("control characters");
    expect(validateProjectEdit("ok", "x".repeat(2001))).toContain("at most 2000");
    expect(validateProjectEdit("Valid Name", "Helpful note")).toBeNull();
  });

  test("formats revision conflict and permission errors clearly", () => {
    expect(formatProjectEditError(new Error("project modified concurrently"))).toContain("Reload the latest version");
    expect(formatProjectEditError(new Error("project not found"))).toContain("permission to edit");
  });
});
