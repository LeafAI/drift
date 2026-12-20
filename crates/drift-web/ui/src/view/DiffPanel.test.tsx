import { expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { newSession } from "../store/model";
import { DiffPanel } from "./DiffPanel";

test("the session inspector keeps only Files and Changes as fixed tabs", () => {
  const html = renderToStaticMarkup(
    <DiffPanel session={newSession("s1")} base="/project" onClose={() => {}} />,
  );
  const tabs = [...html.matchAll(/<button[^>]*role="tab"[^>]*><span>([^<]+)<\/span>/g)];
  expect(tabs.map(tab => tab[1])).toEqual(["Files", "Changes"]);
  expect(html).toContain("No file changes yet.");
});
