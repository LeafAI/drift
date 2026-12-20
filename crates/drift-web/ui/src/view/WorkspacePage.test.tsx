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
    onSetMode={() => {}} getPlan={async () => []} getScheduler={async () => []}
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
  test("integration pages distinguish unavailable inventory and avoid fabricated status", () => {
    expect(page("skills")).toContain("Skill inventory is unavailable from this server.");
    expect(page("mcp")).toContain("MCP server inventory is unavailable from this server.");
    expect(page("mcp")).not.toContain('aria-label="Search MCP tools"');
    expect(page("agents")).toContain("ACP peer inventory is unavailable from this server.");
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
    plan: "Refresh plan", scheduler: "+ New schedule", agents: "+ Add peer", skills: "+ Install skill",
    mcp: "+ Add MCP server", delegations: "Scan saved sessions",
    providers: "Switch session provider", settings: "Save changes",
  } as const;
  for (const key of Object.keys(expected) as Array<keyof typeof expected>) {
    const html = page(key);
    const commands = html.match(/<button[^>]*>[^<]*/g) ?? [];
    expect(commands.filter(command => command.includes(expected[key]))).toHaveLength(1);
    if (["scheduler", "agents", "skills", "mcp"].includes(key)) {
      expect(html).toContain('class="ws-preview"');
    }
  }
  expect(page("settings")).toMatch(/<button[^>]*disabled=""[^>]*>Save changes/);
  expect(page("projects")).toContain("+ New session");
  expect(page("sessions")).toContain('popover="auto"');
});

test("projects expose Import folders and separate registered, archived and unregistered counts for 58 folder groups", () => {
  const manySessions: SessionSummary[] = Array.from({ length: 58 }, (_, i) => ({
    id: `s-${i}`,
    title: `Session ${i}`,
    cwd: `/workspace/group-${i}`,
    updatedAt: "2026-12-19T12:00:00Z",
    active: i % 2 === 0,
  }));
  const manyApp: AppState = { ...emptyApp, sessions: manySessions, activeId: "s-0", open: {}, openOrder: [] };
  const html = renderToStaticMarkup(<WorkspacePage page="projects" app={manyApp} approvalsCount={0} providers={null}
    theme="dark" onThemeChange={() => {}} speechEnabled={false} speechSupported={true}
    onSpeechChange={() => {}} onNavigate={() => {}} onOpenSession={() => {}} onNewSession={() => {}}
    onDeleteSession={() => {}} onOpenProviderDialog={() => {}}
    onSetMode={() => {}} getPlan={async () => []} getScheduler={async () => []}
    onOpenCreateProject={() => {}} onOpenDiscoverProjects={() => {}} />);
  expect(html).toContain("Import folders");
  expect(html).toContain("0 registered · 0 archived · 58 unregistered");
  expect(html).toContain("Unregistered folders: <strong>58</strong>");
});

test("sessions disambiguate duplicate directory basenames and preserve full long paths", () => {
  const longPath = "/Users/dev/" + "very-long-segment-".repeat(8) + "app";
  const dupSessions: SessionSummary[] = [
    { id: "d1", title: "Alpha", cwd: "/org/a/app", updatedAt: "2026-12-19T12:00:00Z", active: true },
    { id: "d2", title: "Beta", cwd: "/org/b/app", updatedAt: "2026-12-18T12:00:00Z", active: false },
    { id: "d3", title: "Long", cwd: longPath, updatedAt: "2026-12-17T12:00:00Z", active: false },
  ];
  const dupApp: AppState = { ...emptyApp, sessions: dupSessions, activeId: "d1", open: {}, openOrder: [] };
  const html = renderToStaticMarkup(<WorkspacePage page="sessions" app={dupApp} approvalsCount={0} providers={null}
    theme="dark" onThemeChange={() => {}} speechEnabled={false} speechSupported={true}
    onSpeechChange={() => {}} onNavigate={() => {}} onOpenSession={() => {}} onNewSession={() => {}}
    onDeleteSession={() => {}} onOpenProviderDialog={() => {}}
    onSetMode={() => {}} getPlan={async () => []} getScheduler={async () => []} />);
  expect(html).toContain("<option value=\"/org/a/app\">app</option>");
  expect(html).toContain("<option value=\"/org/b/app\">app (2)</option>");
  expect(html).toContain(`title="${longPath}"`);
});

test("delegations use a single growing view and omit misleading inline create action", () => {
  const html = page("delegations");
  expect(html).not.toContain("+ New delegation");
  expect(html).not.toContain('class="workspace-delegations"');
  expect(html).toContain('class="workspace-delegations-view"');
  expect(html).toContain("Scan saved sessions");
});

test("scheduler collapses empty execution history with guidance", () => {
  const html = page("scheduler");
  expect(html).toContain('<details class="workspace-disclosure">');
  expect(html).toContain("Execution history (0)");
});
