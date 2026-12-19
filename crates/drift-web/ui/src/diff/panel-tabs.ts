import { displayPath, type FileEntry } from "./ledger";

export type ActivePanelTab =
  | { readonly kind: "changes" }
  | { readonly kind: "files" }
  | { readonly kind: "plan" }
  | { readonly kind: "delegations" }
  | { readonly kind: "scheduler" }
  | { readonly kind: "file"; readonly path: string };

export interface ChangedIndex {
  /** Changed files keyed by their workspace-relative (or fallback display) path. */
  readonly byPath: ReadonlyMap<string, FileEntry>;
  /** Every ancestor directory (relative path) that contains at least one changed file. */
  readonly changedDirs: ReadonlySet<string>;
}

export function normalizeRelPath(filePath: string, base: string): string {
  let rel = displayPath(filePath, base);
  if (rel.startsWith("./")) rel = rel.slice(2);
  if (rel.startsWith("/")) return filePath;
  return rel;
}

export function buildChangedIndex(files: readonly FileEntry[], base: string): ChangedIndex {
  const byPath = new Map<string, FileEntry>();
  const changedDirs = new Set<string>();

  for (const f of files) {
    const rel = normalizeRelPath(f.path, base);
    byPath.set(rel, f);
    // Record every ancestor folder so collapsed directories can be highlighted.
    let idx = rel.lastIndexOf("/");
    while (idx > 0) {
      const dir = rel.slice(0, idx);
      changedDirs.add(dir);
      idx = dir.lastIndexOf("/");
    }
  }

  return { byPath, changedDirs };
}

export function openFileTab(openTabs: readonly string[], path: string): string[] {
  return openTabs.includes(path) ? [...openTabs] : [...openTabs, path];
}

export function closeFileTab(
  openTabs: readonly string[],
  activeTab: ActivePanelTab,
  path: string,
): { openTabs: string[]; activeTab: ActivePanelTab } {
  const idx = openTabs.indexOf(path);
  if (idx === -1) return { openTabs: [...openTabs], activeTab };
  const nextTabs = openTabs.filter((p) => p !== path);
  if (activeTab.kind !== "file" || activeTab.path !== path) {
    return { openTabs: nextTabs, activeTab };
  }
  const fallbackPath = nextTabs[idx] ?? nextTabs[idx - 1];
  return {
    openTabs: nextTabs,
    activeTab: fallbackPath ? { kind: "file", path: fallbackPath } : { kind: "changes" },
  };
}
