/** Workspace navigation is orthogonal to the active ACP session. */
export type NavPage = "chat" | "overview" | "sessions" | "plan" | "scheduler" | "delegations" |
  "agents" | "projects" | "skills" | "mcp" | "providers" | "settings";

export const primaryNavigation = [
  { id: "overview", name: "Overview", icon: "◫" },
  { id: "sessions", name: "Sessions", icon: "▤" },
  { id: "plan", name: "Plan", icon: "☑" },
  { id: "scheduler", name: "Scheduler", icon: "◷" },
  { id: "delegations", name: "Delegations", icon: "⑂" },
  { id: "agents", name: "Agents & Peers", icon: "◇" },
] as const satisfies ReadonlyArray<{ id: NavPage; name: string; icon: string }>;
export const workspaceNavigation = [
  { id: "projects", name: "Projects", icon: "▣" },
  { id: "skills", name: "Skills", icon: "✧" },
  { id: "mcp", name: "MCP Servers", icon: "⌘" },
  { id: "providers", name: "Providers & Models", icon: "◈" },
] as const satisfies ReadonlyArray<{ id: NavPage; name: string; icon: string }>;

export function pageTitle(page: NavPage): string {
  if (page === "chat") return "Session";
  return [...primaryNavigation, ...workspaceNavigation, { id: "settings", name: "Settings" }]
    .find((item) => item.id === page)?.name ?? "Workspace";
}

export function pageFromSearch(search: string): NavPage {
  const value = new URLSearchParams(search).get("page");
  if (value === "settings") return value;
  return [...primaryNavigation, ...workspaceNavigation].find(item => item.id === value)?.id ?? "chat";
}
