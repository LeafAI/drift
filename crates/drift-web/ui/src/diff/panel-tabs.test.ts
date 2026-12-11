import { describe, expect, it } from "bun:test";
import type { FileEntry } from "./ledger";
import { buildChangedIndex, closeFileTab, normalizeRelPath, openFileTab } from "./panel-tabs";

function entry(path: string): FileEntry {
  return { path, edits: [], withheld: [], gaps: [], created: false, lastSeq: 1 };
}

describe("panel-tabs", () => {
  it("normalizes paths relative to base and indexes ancestor directories", () => {
    const base = "/repo/drift";
    const files = [
      entry("/repo/drift/crates/drift-web/src/lib.rs"),
      entry("README.md"),
      entry("./src/main.rs"),
    ];
    const index = buildChangedIndex(files, base);
    expect(index.byPath.has("crates/drift-web/src/lib.rs")).toBe(true);
    expect(index.byPath.has("README.md")).toBe(true);
    expect(index.byPath.has("src/main.rs")).toBe(true);
    expect(index.changedDirs.has("crates")).toBe(true);
    expect(index.changedDirs.has("crates/drift-web")).toBe(true);
    expect(index.changedDirs.has("crates/drift-web/src")).toBe(true);
    expect(index.changedDirs.has("src")).toBe(true);
    expect(index.changedDirs.has("other")).toBe(false);
    expect(normalizeRelPath("/outside/file.txt", base)).toBe("/outside/file.txt");
  });

  it("opens tabs without duplicates and switches cleanly on close", () => {
    let tabs = openFileTab([], "a.ts");
    tabs = openFileTab(tabs, "b.ts");
    tabs = openFileTab(tabs, "a.ts");
    expect(tabs).toEqual(["a.ts", "b.ts"]);

    const closedActive = closeFileTab(tabs, { kind: "file", path: "a.ts" }, "a.ts");
    expect(closedActive.openTabs).toEqual(["b.ts"]);
    expect(closedActive.activeTab).toEqual({ kind: "file", path: "b.ts" });

    const closedLast = closeFileTab(closedActive.openTabs, closedActive.activeTab, "b.ts");
    expect(closedLast.openTabs).toEqual([]);
    expect(closedLast.activeTab).toEqual({ kind: "changes" });
  });
});
