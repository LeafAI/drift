import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import type { SessionSummary } from "../acp/types";
import { newSession, type AppState } from "../store/model";
import { emptyApp } from "../store/model";
import { primaryNavigation, workspaceNavigation, pageFromSearch, pageTitle } from "./navigation";
import { projectGroups, WorkspacePage } from "./WorkspacePage";

const sessions: SessionSummary[] = [
  { id: "s1", title: "Release", cwd: "/src/drift", updatedAt: "2026-12-19T12:00:00Z", active: true },
  { id: "s2", title: "Docs", cwd: "/src/drift", updatedAt: "2026-12-18T11:00:00Z", active: false },
  { id: "s3", title: "Service", cwd: "/srv/api", updatedAt: "2026-12-17T10:00:00Z", active: true },
];
const app: AppState = { ...emptyApp, sessions, activeId: "s1", open: { s1: newSession("s1", "Release") }, openOrder: ["s1"] };
function page(id: Parameters<typeof WorkspacePage>[0]["page"]) {
  return renderToStaticMarkup(<WorkspacePage page={id} app={app} approvalsCount={2} providers={null}
    theme="dark" onThemeChange={() => {}} speechEnabled={false} speechSupported={true}
    onSpeechChange={() => {}} onNavigate={() => {}} onOpenSession={() => {}} onNewSession={() => {}}
    onDeleteSession={() => {}} onOpenProviderDialog={() => {}}
    onSetMode={() => {}} getScheduler={async () => []}
    getHistory={async () => ({ groups: [], scanned: 0 })} onOpenCreateProject={() => {}} />);
}

describe("global workspace pages", () => {
  test("all menu IDs are distinct and have headings", () => {
    const items = [...primaryNavigation, ...workspaceNavigation, { id: "settings" as const }];
    expect(new Set(items.map((item) => item.id)).size).toBe(items.length);
    for (const item of items) {
      const html = page(item.id);
      expect(html).toContain(`data-page="${item.id}"`);
      expect(html).toContain(pageTitle(item.id).replaceAll("&", "&amp;"));
      const heading = html.match(/<header class="workspace-page-heading">([\s\S]*?)<\/header>/)?.[1];
      expect(heading).toBeDefined();
      expect(heading?.includes("+ New session")).toBe(item.id === "sessions");
    }
    expect(page("settings")).toContain('aria-label="Theme preference"');
  });
  test("overview displays real available sessions and pending approvals", () => {
    const html = page("overview");
    expect(html).toContain("Pending approvals");
    expect(html).toContain("Release");
    expect(html).toContain("Docs");
    expect(html).toContain("Delegations");
    expect(html).toContain("View delegations");
  });
  test("sessions include actionable rows and filters", () => {
    const html = page("sessions");
    expect(html).toContain('aria-label="Search sessions"');
    expect(html).toContain('aria-pressed="true"');
    expect(html).toContain("/srv/api");
    expect(html).toContain('aria-label="Delete Release"');
  });
  test("projects group by the exact working directory without duplicate sessions", () => {
    const projects = projectGroups(sessions);
    expect(projects).toHaveLength(2);
    expect(projects[0]!.path).toBe("/src/drift");
    expect(projects[0]!.items.map((s) => s.id)).toEqual(["s1", "s2"]);
    const html = page("projects");
    expect(html).toContain("/src/drift");
    expect(html).toContain("/srv/api");
  });
  test("integration pages show only data from the server and no fabricated status", () => {
    expect(page("skills")).toContain("No skills match the current filter.");
    expect(page("mcp")).toContain("No MCP servers match the current filter.");
    expect(page("agents")).toContain("No ACP peers match the current filter.");
    expect(page("mcp")).not.toContain("Tools loaded");
  });
  test("settings preserve theme controls without hardcoded credential data", () => {
    const html = page("settings");
    expect(html).toContain("Appearance");
    expect(html).toContain("Speak assistant responses");
    expect(html).toContain('aria-label="Theme preference"');
    expect(html).toContain('aria-pressed="true"');
    expect(html).not.toContain("api_key");
  });
});

test("workspace routes accept menu keys and reject unknown pages", () => {
  for (const {id} of [...primaryNavigation, ...workspaceNavigation, {id: "settings" as const}]) {
    expect(pageFromSearch("?tab=a&page=" + id)).toBe(id);
  }
  expect(pageFromSearch("?page=other")).toBe("chat");
});

test("workspace menus expose named controls and only real inventory", () => {
  for (const { id } of [...primaryNavigation, ...workspaceNavigation, { id: "settings" as const }]) {
    for (const [tag] of page(id).matchAll(/<(?:input|select|textarea)\b[^>]*>/g)) {
      expect(tag).toMatch(/\s(?:name|id)="/);
    }
  }
  expect(page("sessions").match(/\+ New session/g)).toHaveLength(1);
  expect(page("agents")).not.toContain("remote-demo-1");
  expect(page("providers")).not.toContain("auth=api_key");
  expect(page("projects")).not.toContain("<strong title=\"/srv/api\">/srv/api");
  expect(page("settings")).toContain('aria-label="Server bind host"');
  expect(page("skills")).toContain("<strong>Source</strong>");
});

test("panels expose one contextual command and label preview-only creation", () => {
  const expected = {
    overview: "Refresh summary", sessions: "+ New session", projects: "+ New project",
    scheduler: "+ New schedule", agents: "+ Add peer", skills: "+ Install skill",
    mcp: "+ Add MCP server", delegations: "Scan saved sessions",
    providers: "Switch session provider", settings: "Save settings",
  } as const;
  for (const key of Object.keys(expected) as Array<keyof typeof expected>) {
    const html = page(key);
    const commands = html.match(/<button[^>]*>[^<]*/g) ?? [];
    expect(commands.filter(command => command.includes(expected[key]))).toHaveLength(1);
    if (["scheduler", "agents", "skills", "mcp"].includes(key)) {
      expect(html).toContain('class="ws-preview"');
    }
  }
  expect(page("settings")).toMatch(/<button[^>]*disabled=""[^>]*>Save settings/);
  expect(page("projects")).toContain("+ New session");
  expect(page("sessions")).toContain('popover="auto"');
});
