import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { Sidebar } from "./Sidebar";

describe("sidebar navigation", () => {
  test("shows global pages, recent sessions, signout and settings", () => {
    const html = renderToStaticMarkup(<Sidebar sessions={[{id:"s1",title:"Release",cwd:"/src",updatedAt:"",active:true}]}
      activeId="s1" page="scheduler" pendingApprovals={2} theme="dark" onThemeChange={() => {}}
      onNavigate={() => {}} onSelect={() => {}} onNew={() => {}} onDelete={() => {}}
      onSignOut={() => {}} onCollapse={() => {}} />);
    for (const name of ["Overview", "Sessions", "Plan", "Scheduler", "Delegations", "Agents &amp; Peers", "Projects", "Skills", "MCP Servers", "Providers &amp; Models", "Settings"])
      expect(html).toContain(name);
    expect(html).toContain('aria-current="page"');
    expect(html).toContain("Release");
    expect(html).toContain("Sign out");
  });
});
