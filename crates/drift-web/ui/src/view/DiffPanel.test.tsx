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

test("changes built from part of a conversation say so, and offer the rest", () => {
  const partial = { ...newSession("s1"), history: { hasMore: true, cursor: { index: 3, ts: "t", digest: "d" }, loading: false, nextKey: 1 } };
  const html = renderToStaticMarkup(
    <DiffPanel session={partial} base="/project" onClose={() => {}} onLoadAllHistory={() => {}} />,
  );
  expect(html).toContain("Showing changes from the loaded part of this conversation.");
  expect(html).toContain("Load the whole conversation");

  const loading = renderToStaticMarkup(
    <DiffPanel session={{ ...partial, history: { ...partial.history, loading: true } }} base="/project" onClose={() => {}} onLoadAllHistory={() => {}} />,
  );
  expect(loading).toContain("disabled");

  const whole = renderToStaticMarkup(
    <DiffPanel session={{ ...partial, history: { ...partial.history, hasMore: false, cursor: null } }} base="/project" onClose={() => {}} onLoadAllHistory={() => {}} />,
  );
  expect(whole).not.toContain("loaded part");
});
