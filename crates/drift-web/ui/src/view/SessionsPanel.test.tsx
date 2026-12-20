import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import type { SessionSummary } from "../acp/types";
import { applyBulkArchive, filterAndSortSessions, SessionsPanel } from "./SessionsPanel";

const sample: SessionSummary[] = [
  { id: "s1", title: "Alpha", active: true, cwd: "/proj/a", updatedAt: "2026-12-19T00:00:00Z" },
  { id: "s2", title: "Beta", active: false, cwd: "/proj/b", updatedAt: "2026-12-18T00:00:00Z" },
];

describe("SessionsPanel filtering, sorting, and cross-owner bulk archive", () => {
  test("filters by status/project and applies custom titles during sort", () => {
    const res = filterAndSortSessions(sample, {
      query: "",
      status: "all",
      projectFilter: "all",
      sortKey: "title",
      archivedIds: new Set(["s2"]),
      customTitles: { s2: "AAA Renamed" },
    });
    expect(res[0]?.id).toBe("s2");
  });

  test("rejects unauthorized IDs in bulk archive without affecting owners", () => {
    const { nextArchived, outcomes } = applyBulkArchive(
      ["s1", "foreign-999"],
      new Set(["s1", "s2"]),
      true,
      new Set(),
    );
    expect(nextArchived.has("s1")).toBe(true);
    expect(nextArchived.has("foreign-999")).toBe(false);
    expect(outcomes.find((o) => o.id === "foreign-999")?.ok).toBe(false);
  });
});

test("active and historical sessions each have a Copy session ID menu action", () => {
  const html = renderToStaticMarkup(<SessionsPanel sessions={sample} activeId="s1"
    onOpenSession={() => {}} onNewSession={() => {}} onDeleteSession={() => {}} />);
  for (const { title } of sample) {
    const menu = html.split('role="group" aria-label="Actions for ' + title + '"')[1]?.split("</div>")[0];
    expect(menu).toContain(">Copy session ID</button>");
  }
});
