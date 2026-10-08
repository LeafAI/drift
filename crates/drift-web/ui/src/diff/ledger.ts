/**
 * What changed, per file, over a session.
 *
 * The agent edits a file several times; the user wants to see the net effect
 * ("what did this session do to `manager.rs`?"), not a pile of fragments.
 * The ledger takes every diff the server reported and, per file, keeps the
 * edits in order and derives:
 *
 * - the **cumulative** change: the file as it was before the first edit,
 *   against the file as it is after the last;
 * - whether the edits **chain** -- each edit's "before" equals the previous
 *   edit's "after". They do when nothing else touched the file. When they do
 *   not (a shell command, another tool, or the user changed it in between),
 *   the cumulative diff would credit the agent with changes it did not make or
 *   hide ones it did, so the ledger says so instead of pretending.
 *
 * Pure and recomputed from the tool records, which are already idempotent
 * across replay, so a reloaded session produces the same ledger.
 */

import type { DiffTruncation, ToolContent } from "../acp/types";
import type { ToolRecord } from "../store/model";
import { computeDiff, type DiffResult } from "./engine";

export interface Edit {
  readonly toolId: string;
  readonly toolName: string;
  /** Absent: this edit created the file. */
  readonly oldText: string | undefined;
  readonly newText: string;
  /** Order seen, 0-based across the whole session. */
  readonly seq: number;
}

/** A change the server declined to send because the file was too large. */
export interface WithheldEdit {
  readonly toolId: string;
  readonly toolName: string;
  readonly oldBytes: number | null;
  readonly newBytes: number;
  readonly seq: number;
}

export type Gap = {
  /** Between edit `after` and edit `after + 1` (indices into `edits`), the file changed by something else. */
  readonly after: number;
};

export interface FileEntry {
  readonly path: string;
  readonly edits: readonly Edit[];
  readonly withheld: readonly WithheldEdit[];
  /** The edits do not form an unbroken chain; the cumulative diff is unreliable. */
  readonly gaps: readonly Gap[];
  /** The first edit made the file (it did not exist before). */
  readonly created: boolean;
  /** Seq of the last thing that touched the file, for ordering. */
  readonly lastSeq: number;
}

export interface Ledger {
  readonly files: readonly FileEntry[];
}

/** The text of `diff` blocks in a tool record, plus a too-large note if any. */
function diffsOf(tool: ToolRecord): { diffs: Array<Extract<ToolContent, { type: "diff" }>>; withheld?: DiffTruncation } {
  const diffs = tool.content.filter((c): c is Extract<ToolContent, { type: "diff" }> => c.type === "diff");
  return tool.truncation ? { diffs, withheld: tool.truncation } : { diffs };
}

/**
 * Builds the ledger from a session's tool records, in the order the calls
 * appeared in the transcript. Failed calls changed nothing and are skipped.
 */
export function buildLedger(orderedToolIds: readonly string[], tools: Readonly<Record<string, ToolRecord>>): Ledger {
  const byPath = new Map<string, { edits: Edit[]; withheld: WithheldEdit[]; lastSeq: number }>();
  let seq = 0;
  for (const id of orderedToolIds) {
    const tool = tools[id];
    if (!tool || tool.status === "failed") continue;
    const { diffs, withheld } = diffsOf(tool);
    for (const d of diffs) {
      const entry = byPath.get(d.path) ?? { edits: [], withheld: [], lastSeq: -1 };
      const s = seq++;
      entry.edits.push({ toolId: tool.id, toolName: tool.title, oldText: d.oldText, newText: d.newText, seq: s });
      entry.lastSeq = s;
      byPath.set(d.path, entry);
    }
    if (withheld) {
      const entry = byPath.get(withheld.path) ?? { edits: [], withheld: [], lastSeq: -1 };
      const s = seq++;
      entry.withheld.push({ toolId: tool.id, toolName: tool.title, oldBytes: withheld.oldBytes, newBytes: withheld.newBytes, seq: s });
      entry.lastSeq = s;
      byPath.set(withheld.path, entry);
    }
  }

  const files: FileEntry[] = [];
  for (const [path, e] of byPath) {
    const gaps: Gap[] = [];
    for (let i = 1; i < e.edits.length; i++) {
      const prev = e.edits[i - 1]!;
      const cur = e.edits[i]!;
      // A file the previous edit left in some state, and this edit then
      // "created" or saw in a different state, was changed in between.
      if (cur.oldText !== prev.newText) gaps.push({ after: i - 1 });
    }
    // A change the server withheld sits between edits we can see and breaks the chain too.
    const sorted = [...e.edits].sort((a, b) => a.seq - b.seq);
    for (const w of e.withheld) {
      const idx = sorted.findIndex((x) => x.seq > w.seq);
      const after = idx === -1 ? sorted.length - 1 : idx - 1;
      if (after >= 0 && !gaps.some((g) => g.after === after)) gaps.push({ after });
    }
    gaps.sort((a, b) => a.after - b.after);
    files.push({
      path,
      edits: e.edits,
      withheld: e.withheld,
      gaps,
      created: e.edits[0]?.oldText === undefined && e.edits.length > 0,
      lastSeq: e.lastSeq,
    });
  }
  files.sort((a, b) => a.lastSeq - b.lastSeq);
  return { files };
}

export interface FileDiff {
  readonly entry: FileEntry;
  /** The net change across every edit we can see. */
  readonly cumulative: DiffResult | null;
  readonly added: number;
  readonly removed: number;
}

/** Cumulative diff for one file: before the first edit, after the last. */
export function cumulativeDiff(entry: FileEntry): FileDiff {
  const first = entry.edits[0];
  const last = entry.edits[entry.edits.length - 1];
  if (!first || !last) return { entry, cumulative: null, added: 0, removed: 0 };
  const cumulative = computeDiff(first.oldText, last.newText);
  return cumulative.status === "ok"
    ? { entry, cumulative, added: cumulative.added, removed: cumulative.removed }
    : { entry, cumulative, added: 0, removed: 0 };
}

/** One edit on its own. */
export function editDiff(edit: Edit): DiffResult {
  return computeDiff(edit.oldText, edit.newText);
}

/** The path split for display: directory, then file name. */
export function splitPath(path: string): { dir: string; name: string } {
  const i = path.lastIndexOf("/");
  return i === -1 ? { dir: "", name: path } : { dir: path.slice(0, i), name: path.slice(i + 1) };
}

/** A path relative to `base` when it is inside it, otherwise unchanged. */
export function displayPath(path: string, base: string): string {
  if (!base) return path;
  const prefix = base.endsWith("/") ? base : `${base}/`;
  return path.startsWith(prefix) ? path.slice(prefix.length) : path;
}
