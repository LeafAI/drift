import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import type { SessionSummary } from "../acp/types";
import { ProjectDetailView, splitProjectSessions } from "./ProjectDetailView";

const sampleProject = {
  id: "proj-1",
  owner: "alice",
  canonicalDir: "/srv/alpha",
  name: "Alpha",
  description: "Primary API",
  createdAt: "2026-12-19T00:00:00Z",
  updatedAt: "2026-12-19T01:00:00Z",
  archived: false,
  revision: 1,
};

const sampleSessions: SessionSummary[] = [
  { id: "s1", title: "Live work", cwd: "/srv/alpha", updatedAt: "2026-12-19T01:00:00Z", active: true },
  { id: "s2", title: "Past debug", cwd: "/srv/alpha/", updatedAt: "2026-12-18T00:00:00Z", active: false },
  { id: "s3", title: "Other repo", cwd: "/srv/beta", updatedAt: "2026-12-19T00:00:00Z", active: true },
];

describe("ProjectDetailView", () => {
  test("splits active and historical sessions matching canonical directory", () => {
    const split = splitProjectSessions(sampleSessions, "/srv/alpha");
    expect(split.active.map((s) => s.id)).toEqual(["s1"]);
    expect(split.historical.map((s) => s.id)).toEqual(["s2"]);
  });

  test("renders zero-session project cleanly with metadata and actions", () => {
    const noop = () => {};
    const html = renderToStaticMarkup(
      <ProjectDetailView
        project={sampleProject}
        sessions={[]}
        onBack={noop}
        onNewSession={noop}
        onOpenSession={noop}
      />,
    );
    expect(html).toContain("Alpha");
    expect(html).toContain("/srv/alpha");
    expect(html).toContain("Primary API");
    expect(html).toContain("Active");
    expect(html).toContain("No sessions yet for this project");
  });

  test("renders loading and error states clearly", () => {
    const noop = () => {};
    const loadingHtml = renderToStaticMarkup(
      <ProjectDetailView project={null} sessions={[]} loading onBack={noop} onNewSession={noop} onOpenSession={noop} />,
    );
    expect(loadingHtml).toContain("Loading project details");

    const errorHtml = renderToStaticMarkup(
      <ProjectDetailView
        project={null}
        sessions={[]}
        error="Access denied"
        onBack={noop}
        onRetry={noop}
        onNewSession={noop}
        onOpenSession={noop}
      />,
    );
    expect(errorHtml).toContain("Access denied");
    expect(errorHtml).toContain("Retry");
  });

  test("renders active and historical session labels distinctly", () => {
    const noop = () => {};
    const html = renderToStaticMarkup(
      <ProjectDetailView
        project={sampleProject}
        sessions={sampleSessions}
        onBack={noop}
        onNewSession={noop}
        onOpenSession={noop}
      />,
    );
    expect(html).toContain("Active sessions (1)");
    expect(html).toContain("Historical sessions (1)");
    expect(html).toContain("Live work");
    expect(html).toContain("Past debug");
    expect(html).not.toContain("Other repo");
  });

  test("disables new session and offers restore when project is archived", () => {
    const noop = () => {};
    const archivedProject = { ...sampleProject, archived: true };
    const html = renderToStaticMarkup(
      <ProjectDetailView
        project={archivedProject}
        sessions={sampleSessions}
        onBack={noop}
        onNewSession={noop}
        onOpenSession={noop}
        onToggleArchive={noop}
      />,
    );
    expect(html).toContain("This project is archived.");
    expect(html).toContain("Restore");
    expect(html).toContain("disabled");
    expect(html).toContain("Live work");
  });
});
