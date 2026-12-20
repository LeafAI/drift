import { expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { newSession } from "../store/model";
import { filterPlans, PlanPanel } from "./PlanPanel";

test("plan filters preserve session boundaries, item order and overall counts", () => {
  const groups = [
    { id: "a", title: "Release", items: [
      { id: "1", order: 1, content: "Review", status: "closed" },
      { id: "2", order: 2, content: "Package", status: "in_progress" },
    ] },
    { id: "b", title: "Release", items: [
      { id: "1", order: 1, content: "Publish", status: "open" },
    ] },
    { id: "c", title: "Unavailable", items: null },
  ];
  const open = filterPlans(groups, "open");
  expect(open.counts).toEqual({ open: 2, in_progress: 1, closed: 1, all: 3 });
  expect(open.visible.map(g => [g.id, g.items[0]?.content])).toEqual([["a", "Package"], ["b", "Publish"]]);
  expect(filterPlans(groups, "closed").visible[0]?.items[0]?.content).toBe("Review");
  expect(filterPlans(groups, "in_progress").visible.map(g => g.id)).toEqual(["a"]);
  expect(filterPlans(groups, "all").visible.flatMap(g => g.items.map(i => i.content))).toEqual(["Review", "Package", "Publish"]);
});

test("Plan explains its session scope and provides refresh and filters when sessions are open", () => {
  const props = { getPlan: async () => [], onOpenSession: () => {} };
  const empty = renderToStaticMarkup(<PlanPanel {...props} sessions={[]} />);
  expect(empty).toContain("Open a session to see its plan.");
  const html = renderToStaticMarkup(<PlanPanel {...props} sessions={[newSession("a")]} />);
  expect(html).toContain("Refresh plan");
  expect(html).toContain('aria-label="Filter plan items"');
  expect(html).toContain("Loading plans");
});
