/**
 * Line diffs, folded for display.
 *
 * Pure: text in, rows out. The comparison itself is the `diff` package's
 * Myers implementation; everything around it -- numbering, folding, limits,
 * the cases where it cannot answer -- is here, so it can be tested without a
 * browser.
 *
 * The inputs are file contents chosen by a model and by whoever wrote the
 * files, so the work is bounded on every axis: lines per side, how far the
 * algorithm may search, and how many rows may reach the page. Past a bound the
 * result says *why* it is unavailable instead of freezing the tab.
 */

import { diffLines } from "diff";

/** Unchanged lines kept on each side of a change. */
export const CONTEXT_LINES = 3;
/** Larger than this on either side and the diff is not attempted. */
export const MAX_LINES_PER_SIDE = 20_000;
/** How far the algorithm may search before giving up on a mostly-rewritten file. */
export const MAX_EDIT_LENGTH = 2_000;
/** More displayed rows than this and the page would stall; the diff is withheld. */
export const MAX_ROWS = 6_000;

export interface Line {
  readonly kind: "ctx" | "add" | "del";
  /** The line without its terminator. */
  readonly text: string;
  readonly oldNo: number | null;
  readonly newNo: number | null;
  /** The line ended in CRLF. Shown, because a CRLF/LF swap otherwise looks like no change. */
  readonly crlf?: true;
  /** The file ended on this line with no newline after it. */
  readonly noEol?: true;
}

/** A run of unchanged lines hidden behind "N unmodified lines". */
export interface Fold {
  readonly kind: "fold";
  readonly hidden: readonly Line[];
}

export type Row = Line | Fold;

export type Unavailable = "too_many_lines" | "too_different" | "too_many_rows";

export type DiffResult =
  | {
      readonly status: "ok";
      readonly rows: readonly Row[];
      readonly added: number;
      readonly removed: number;
      /** Both sides are the same text. */
      readonly identical: boolean;
    }
  | {
      readonly status: "unavailable";
      readonly reason: Unavailable;
      readonly oldLines: number;
      readonly newLines: number;
    };

export function countLines(text: string): number {
  if (text === "") return 0;
  const parts = text.split("\n");
  return text.endsWith("\n") ? parts.length - 1 : parts.length;
}

/** Splits a diff part into lines, remembering terminators. */
function linesOf(value: string): Array<{ text: string; crlf: boolean; noEol: boolean }> {
  if (value === "") return [];
  const parts = value.split("\n");
  const endsWithNewline = value.endsWith("\n");
  if (endsWithNewline) parts.pop();
  return parts.map((raw, i) => {
    const crlf = raw.endsWith("\r");
    return {
      text: crlf ? raw.slice(0, -1) : raw,
      crlf,
      noEol: !endsWithNewline && i === parts.length - 1,
    };
  });
}

/** A run of text for one kind of change, as the line-diff library reports it. */
interface Part {
  readonly value: string;
  readonly added?: boolean;
  readonly removed?: boolean;
}

/**
 * Splits text into lines *with* their terminators, so two lines compare equal
 * only if their endings do too (`b` and `b\n` differ, as do CRLF and LF).
 */
function segments(text: string): string[] {
  if (text === "") return [];
  const out: string[] = [];
  let start = 0;
  for (let i = text.indexOf("\n"); i !== -1; i = text.indexOf("\n", start)) {
    out.push(text.slice(start, i + 1));
    start = i + 1;
  }
  if (start < text.length) out.push(text.slice(start));
  return out;
}

/**
 * The parts of a diff, or `undefined` if it is too different to compute.
 *
 * The common head and tail are peeled off first. That is cheap, and it matters
 * for correctness of the *limit*: the search cost grows with how much differs,
 * not with file size, so a 5 000-line block inserted into a file (or a whole
 * new file) is a trivial diff that must not trip a limit meant for rewrites.
 * Once the head and tail are gone, a pure insertion or deletion is just that,
 * and needs no search at all.
 */
function diffParts(before: string, after: string): Part[] | undefined {
  const a = segments(before);
  const b = segments(after);
  let head = 0;
  while (head < a.length && head < b.length && a[head] === b[head]) head++;
  let tail = 0;
  while (tail < a.length - head && tail < b.length - head && a[a.length - 1 - tail] === b[b.length - 1 - tail]) {
    tail++;
  }
  const midA = a.slice(head, a.length - tail).join("");
  const midB = b.slice(head, b.length - tail).join("");

  let middle: Part[];
  if (midA === "" && midB === "") middle = [];
  else if (midA === "") middle = [{ value: midB, added: true }];
  else if (midB === "") middle = [{ value: midA, removed: true }];
  else {
    const found = diffLines(midA, midB, { maxEditLength: MAX_EDIT_LENGTH });
    // `undefined`: the algorithm gave up (a near-total rewrite of a large file).
    if (found === undefined) return undefined;
    middle = found;
  }

  const parts: Part[] = [];
  if (head > 0) parts.push({ value: a.slice(0, head).join("") });
  parts.push(...middle);
  if (tail > 0) parts.push({ value: a.slice(a.length - tail).join("") });
  return parts;
}

/**
 * Diffs `oldText` (absent for a file that did not exist) against `newText`.
 */
export function computeDiff(oldText: string | undefined, newText: string): DiffResult {
  const before = oldText ?? "";
  const oldLines = countLines(before);
  const newLines = countLines(newText);
  if (oldLines > MAX_LINES_PER_SIDE || newLines > MAX_LINES_PER_SIDE) {
    return { status: "unavailable", reason: "too_many_lines", oldLines, newLines };
  }

  const parts = diffParts(before, newText);
  if (parts === undefined) {
    return { status: "unavailable", reason: "too_different", oldLines, newLines };
  }

  const flat: Line[] = [];
  let oldNo = 1;
  let newNo = 1;
  let added = 0;
  let removed = 0;
  for (const part of parts) {
    for (const l of linesOf(part.value)) {
      const flags = { ...(l.crlf && { crlf: true as const }), ...(l.noEol && { noEol: true as const }) };
      if (part.added) {
        flat.push({ kind: "add", text: l.text, oldNo: null, newNo: newNo++, ...flags });
        added++;
      } else if (part.removed) {
        flat.push({ kind: "del", text: l.text, oldNo: oldNo++, newNo: null, ...flags });
        removed++;
      } else {
        flat.push({ kind: "ctx", text: l.text, oldNo: oldNo++, newNo: newNo++, ...flags });
      }
    }
  }

  // An end-of-file newline change shows up as a deleted and an added line, so
  // "no added or removed lines" is exactly "the same text".
  const rows = fold(flat);
  if (rows.length > MAX_ROWS) {
    return { status: "unavailable", reason: "too_many_rows", oldLines, newLines };
  }
  return { status: "ok", rows, added, removed, identical: added === 0 && removed === 0 };
}

/**
 * Keeps `CONTEXT_LINES` of unchanged text around every change and replaces the
 * rest with a fold. A run of a single line is shown rather than folded: "1
 * unmodified line" saves nothing.
 */
export function fold(lines: readonly Line[], context = CONTEXT_LINES): Row[] {
  const keep = new Array<boolean>(lines.length).fill(false);
  lines.forEach((l, i) => {
    if (l.kind === "ctx") return;
    for (let j = Math.max(0, i - context); j <= Math.min(lines.length - 1, i + context); j++) keep[j] = true;
  });
  const out: Row[] = [];
  let i = 0;
  while (i < lines.length) {
    if (keep[i]) {
      out.push(lines[i]!);
      i++;
      continue;
    }
    let j = i;
    while (j < lines.length && !keep[j]) j++;
    const hidden = lines.slice(i, j);
    if (hidden.length >= 2) out.push({ kind: "fold", hidden });
    else out.push(...hidden);
    i = j;
  }
  return out;
}

/** Whether a changed row is one the user should look at (not a fold or context). */
export function isChange(r: Row): r is Line {
  return r.kind === "add" || r.kind === "del";
}
