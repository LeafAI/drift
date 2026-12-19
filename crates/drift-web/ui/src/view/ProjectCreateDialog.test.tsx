import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { ProjectCreateDialog, formatProjectCreationError } from "./ProjectCreateDialog";
import type { SessionSummary } from "../acp/types";

const sessions: SessionSummary[] = [
  { id: "s1", cwd: "/projects/drift", title: "One", updatedAt: "", active: true },
];

describe("ProjectCreateDialog", () => {
  test("renders name, optional description, and directory inputs with submit disabled initially", () => {
    const html = renderToStaticMarkup(
      <ProjectCreateDialog
        sessions={sessions}
        onClose={() => {}}
        onSubmitProject={async () => ({
          id: "p1",
          name: "Drift",
          canonicalDir: "/projects/drift",
          description: "",
          archived: false, revision: 1,
          createdAt: "",
          updatedAt: "",
        })}
      />,
    );
    expect(html).toContain('aria-label="Project name"');
    expect(html).toContain('aria-label="Project description"');
    expect(html).toContain('aria-label="Project directory"');
    expect(html).toContain("Register project");
    expect(html).toContain('disabled=""');
  });

  test("formats duplicate, permission, and invalid path errors clearly", () => {
    expect(formatProjectCreationError(new Error("duplicate directory"))).toContain("already registered");
    expect(formatProjectCreationError(new Error("permission denied"))).toContain("Permission denied");
    expect(formatProjectCreationError(new Error("path traversal rejected"))).toContain("authorized directory");
  });

  test("exposes folder browser only when authorized roots exist", () => {
    const html = renderToStaticMarkup(
      <ProjectCreateDialog
        sessions={[]}
        allowServerWorkspace={false}
        listProjectDirs={async () => ({ root: "/private", path: "", entries: [], truncated: false })}
        onClose={() => {}}
        onSubmitProject={async () => ({
          id: "p1",
          name: "Drift",
          canonicalDir: "/private",
          description: "",
          archived: false, revision: 1,
          createdAt: "",
          updatedAt: "",
        })}
      />,
    );
    expect(html).not.toContain("Browse server folders");
  });
});
