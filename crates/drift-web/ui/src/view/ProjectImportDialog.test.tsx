import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import type { DiscoverProjectsResult } from "../acp/client";
import { ProjectImportDialog } from "./ProjectImportDialog";

describe("ProjectImportDialog", () => {
  test("renders candidates, already-registered badge, and skipped reasons", () => {
    const data: DiscoverProjectsResult = {
      candidates: [
        {
          canonicalDir: "/srv/alpha",
          suggestedName: "alpha",
          sessionCount: 3,
          alreadyRegistered: false,
        },
        {
          canonicalDir: "/srv/beta",
          suggestedName: "beta",
          sessionCount: 1,
          alreadyRegistered: true,
          projectId: "proj-beta",
        },
      ],
      skipped: [
        {
          directory: "/srv/missing",
          reason: "directory does not exist",
          sessionCount: 2,
        },
      ],
    };
    const emptyImport = { imported: [], skipped: [] };
    const html = renderToStaticMarkup(
      <ProjectImportDialog
        initialData={data}
        onDiscover={async () => data}
        onImport={async () => emptyImport}
        onClose={() => {}}
      />,
    );
    expect(html).toContain("Discover historical projects");
    expect(html).toContain("alpha");
    expect(html).toContain("3 sessions");
    expect(html).toContain("Already registered");
    expect(html).toContain("/srv/missing");
    expect(html).toContain("directory does not exist");
    expect(html).toContain("Import selected (1)");
  });

  test("renders empty state when no historical directories exist", () => {
    const empty: DiscoverProjectsResult = { candidates: [], skipped: [] };
    const emptyImport = { imported: [], skipped: [] };
    const html = renderToStaticMarkup(
      <ProjectImportDialog
        initialData={empty}
        onDiscover={async () => empty}
        onImport={async () => emptyImport}
        onClose={() => {}}
      />,
    );
    expect(html).toContain("No historical session directories found.");
    expect(html).toContain("disabled");
  });
});
