import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { isAbsoluteProjectFolder, recentProjectFolders, ProjectFolderDialog } from "./ProjectFolderDialog";
import type { SessionSummary } from "../acp/types";

const sessions: SessionSummary[] = [
  { id: "s1", cwd: "/projects/drift", title: "One", updatedAt: "" },
  { id: "s2", cwd: "/projects/drift", title: "Two", updatedAt: "" },
  { id: "s3", cwd: "/projects/api", title: "Three", updatedAt: "" },
  { id: "s4", cwd: "", title: "Legacy", updatedAt: "" },
];

function render(initialPath = "", withProvider = false) {
  return renderToStaticMarkup(<ProjectFolderDialog sessions={sessions} initialPath={initialPath}
    withProvider={withProvider} onClose={() => {}} onCreate={async () => true} />);
}

describe("new session requires a project folder", () => {
  test("accepts server-side absolute paths but rejects empty and relative directories", () => {
    for (const path of ["", " ", "src", "./src", "../src", "~/src", "project/test"])
      expect(isAbsoluteProjectFolder(path)).toBe(false);
    for (const path of ["/Users/me/src/drift", " /tmp/project ", "C:\\Projects", "C:/Projects", "\\\\server\\share"])
      expect(isAbsoluteProjectFolder(path)).toBe(true);
  });
  test("deduplicates known project folders and skips legacy empty paths", () => {
    expect(recentProjectFolders(sessions)).toEqual(["/projects/drift", "/projects/api"]);
  });
  test("creation is disabled until the user explicitly chooses a folder", () => {
    const html = render();
    expect(html).toContain('aria-label="Project folder"');
    expect(html).toContain("Recent project folders");
    expect(html).toContain("/projects/drift");
    expect(html).toContain('disabled=""');
    expect(html).toContain("Create session");
  });
  test("existing project choice is prefilled and provider flow remains explicit", () => {
    const html = render("/projects/api", true);
    expect(html).toContain('value="/projects/api"');
    expect(html).toContain("Continue to provider");
    expect(html).toContain('aria-pressed="true"');
  });
  test("a signed-in user without owned sessions cannot browse the daemon workspace", () => {
    const html = renderToStaticMarkup(<ProjectFolderDialog sessions={[]} withProvider={false}
      allowServerWorkspace={false}
      listProjectDirs={async () => ({root:"/private",path:"",entries:[],truncated:false})}
      onClose={() => {}} onCreate={async () => true} />);
    expect(html).not.toContain("Browse server folders");
    expect(html).toContain("Project folder");
  });

  test("create-folder action is exposed only when supported by the server", () => {
    const html = renderToStaticMarkup(<ProjectFolderDialog sessions={sessions} withProvider={false} allowServerWorkspace={true}
      listProjectDirs={async () => ({root:"/projects",path:"",entries:[],truncated:false})}
      createProjectDir={async () => ({root:"/projects",path:"created"})}
      onClose={() => {}} onCreate={async () => true} />);
    expect(html).toContain("Browse server folders");
    expect(html).not.toContain("Create folder"); // only after expanding the browser
  });

  test("folder browser requires an explicit selection", () => {
    const html = renderToStaticMarkup(<ProjectFolderDialog sessions={sessions}
      withProvider={false} allowServerWorkspace={true} listProjectDirs={async () => ({root:"/projects",path:"",entries:[],truncated:false})}
      onClose={() => {}} onCreate={async () => true} />);
    expect(html).toContain("Browse server folders");
    expect(html).toContain('aria-expanded="false"');
    expect(html).toContain('disabled=""');
  });

  test("relative folders cannot be submitted", () => {
    const html = render("./relative");
    expect(html).toContain('aria-invalid="true"');
    expect(html).toContain("Enter an absolute folder path");
  });
});
