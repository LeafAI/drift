import { describe, expect, test } from "bun:test";
import { buildProjectRows, validateProjectPath } from "./ProjectsPanel";

describe("ProjectsPanel merging, archive filtering, and path validation", () => {
  test("merges registered projects with session folders and filters archived entries", () => {
    const rows = buildProjectRows(
      [
        { id: "p1", name: "Drift", canonicalDir: "/src/drift", description: "", archived: false, createdAt: "2026-12-01T00:00:00Z", updatedAt: "2026-12-01T00:00:00Z", revision: 1 },
        { id: "p2", name: "Old", canonicalDir: "/src/old", description: "", archived: true, createdAt: "2026-12-01T00:00:00Z", updatedAt: "2026-12-01T00:00:00Z", revision: 1 },
      ],
      [
        { path: "/src/drift", items: [{ id: "s1", title: "One", active: true, cwd: "/src/drift", updatedAt: "2026-12-19T00:00:00Z" }] },
        { path: "/src/scratch", items: [{ id: "s2", title: "Two", active: false, cwd: "/src/scratch", updatedAt: "2026-12-18T00:00:00Z" }] },
      ],
      false,
    );
    expect(rows.some((r) => r.id === "p1" && r.sessionCount === 1)).toBe(true);
    expect(rows.some((r) => r.id === "p2")).toBe(false);
    expect(rows.some((r) => r.path === "/src/scratch" && !r.registered)).toBe(true);
  });

  test("rejects traversal paths", () => {
    expect(validateProjectPath("/src/../etc")).toContain("traversal");
    expect(validateProjectPath("/src/drift")).toBeNull();
  });
});
