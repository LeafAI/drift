import { describe, expect, test } from "bun:test";
import {
  computeDiff, countLines, fold, isChange, CONTEXT_LINES, MAX_LINES_PER_SIDE, MAX_ROWS, type Line, type Row,
} from "./engine";

const ok = (a: string | undefined, b: string) => {
  const r = computeDiff(a, b);
  if (r.status !== "ok") throw new Error(`expected ok, got ${JSON.stringify(r)}`);
  return r;
};
const lines = (rows: readonly Row[]) => rows.filter((r): r is Line => r.kind !== "fold");
const kinds = (rows: readonly Row[]) => rows.map((r) => (r.kind === "fold" ? `fold${r.hidden.length}` : r.kind));
const nums = (n: number) => Array.from({ length: n }, (_, i) => `line ${i + 1}`);

describe("basic diffs", () => {
  test("a changed line is a deletion then an addition, with both numbers", () => {
    const r = ok("a\nb\nc\n", "a\nB\nc\n");
    expect(r.added).toBe(1);
    expect(r.removed).toBe(1);
    expect(lines(r.rows).map((l) => [l.kind, l.text, l.oldNo, l.newNo])).toEqual([
      ["ctx", "a", 1, 1], ["del", "b", 2, null], ["add", "B", null, 2], ["ctx", "c", 3, 3],
    ]);
  });

  test("a new file is all additions, numbered from 1", () => {
    const r = ok(undefined, "x\ny\n");
    expect(r.added).toBe(2);
    expect(r.removed).toBe(0);
    expect(lines(r.rows).map((l) => [l.kind, l.newNo, l.oldNo])).toEqual([["add", 1, null], ["add", 2, null]]);
  });

  test("an empty old text is the same as a new file", () => {
    expect(ok("", "x\n").added).toBe(1);
  });

  test("emptying a file is all deletions", () => {
    const r = ok("a\nb\n", "");
    expect([r.added, r.removed]).toEqual([0, 2]);
  });

  test("identical text is reported as identical, with no changes to show", () => {
    const r = ok("same\nthing\n", "same\nthing\n");
    expect(r.identical).toBe(true);
    expect(r.rows.some(isChange)).toBe(false);
  });

  test("two empty texts are identical", () => expect(ok("", "").identical).toBe(true));
});

describe("line endings", () => {
  test("a file with no trailing newline marks its last line", () => {
    const r = ok("a\nb", "a\nb\nc");
    const last = lines(r.rows).filter((l) => l.noEol);
    expect(last.length).toBeGreaterThan(0);
    expect(last.every((l) => l.text === "b" || l.text === "c")).toBe(true);
  });

  test("adding only the final newline is a visible change, not 'identical'", () => {
    const r = ok("a\nb", "a\nb\n");
    expect(r.identical).toBe(false);
    expect([r.added, r.removed]).toEqual([1, 1]);
  });

  test("CRLF <-> LF changes every line, and the rows say which ending each had", () => {
    const r = ok("a\r\nb\r\n", "a\nb\n");
    expect([r.added, r.removed]).toEqual([2, 2]);
    expect(lines(r.rows).filter((l) => l.kind === "del").every((l) => l.crlf === true)).toBe(true);
    expect(lines(r.rows).filter((l) => l.kind === "add").every((l) => l.crlf === undefined)).toBe(true);
    // The text itself carries no stray carriage return.
    expect(lines(r.rows).every((l) => !l.text.includes("\r"))).toBe(true);
  });

  test("a CRLF file edited in one line keeps the others as unchanged context", () => {
    const r = ok("a\r\nb\r\nc\r\n", "a\r\nB\r\nc\r\n");
    expect([r.added, r.removed]).toEqual([1, 1]);
  });
});

describe("unicode and blanks", () => {
  test("multibyte text round-trips", () => {
    const r = ok("héllo\n世界\n", "héllo\n世界!\n");
    expect(lines(r.rows).map((l) => l.text)).toEqual(["héllo", "世界", "世界!"]);
  });

  test("blank lines are lines", () => {
    const r = ok("a\n\n\nb\n", "a\n\nb\n");
    expect([r.added, r.removed]).toEqual([0, 1]);
    expect(lines(r.rows).filter((l) => l.kind === "del")[0]!.text).toBe("");
  });
});

describe("numbering", () => {
  test("old and new numbers stay consistent across additions and deletions", () => {
    const r = ok("1\n2\n3\n4\n5\n", "1\nX\nY\n4\n5\n6\n");
    let o = 0;
    let n = 0;
    for (const l of lines(r.rows)) {
      if (l.kind !== "add") expect(l.oldNo).toBe(++o);
      if (l.kind !== "del") expect(l.newNo).toBe(++n);
    }
    expect(o).toBe(5);
    expect(n).toBe(6);
  });
});

describe("folding", () => {
  test("keeps context around a change and folds the rest, counting what it hid", () => {
    const old = nums(100);
    const next = [...old];
    next[49] = "CHANGED";
    const r = ok(old.join("\n") + "\n", next.join("\n") + "\n");
    expect(kinds(r.rows)).toEqual(["fold46", "ctx", "ctx", "ctx", "del", "add", "ctx", "ctx", "ctx", "fold47"]);
    expect(CONTEXT_LINES).toBe(3);
    const hidden = r.rows.filter((x) => x.kind === "fold").reduce((s, x) => s + (x.kind === "fold" ? x.hidden.length : 0), 0);
    expect(hidden).toBe(93);
  });

  test("two nearby changes share their context instead of folding between them", () => {
    const old = nums(30);
    const next = [...old];
    next[10] = "A";
    next[15] = "B";
    const r = ok(old.join("\n") + "\n", next.join("\n") + "\n");
    expect(kinds(r.rows).filter((k) => k.startsWith("fold"))).toEqual(["fold7", "fold11"]);
  });

  test("two distant changes get a fold between them", () => {
    const old = nums(60);
    const next = [...old];
    next[5] = "A";
    next[50] = "B";
    const r = ok(old.join("\n") + "\n", next.join("\n") + "\n");
    expect(kinds(r.rows).filter((k) => k.startsWith("fold")).length).toBe(3);
  });

  test("a single hidden line is shown rather than folded", () => {
    const l = (n: number): Line => ({ kind: "ctx", text: `l${n}`, oldNo: n, newNo: n });
    const change: Line = { kind: "add", text: "x", oldNo: null, newNo: 99 };
    // 3 context + 1 gap + 3 context + change: the gap line is exactly one.
    const rows = fold([change, l(1), l(2), l(3), l(4), l(5), l(6), l(7), change]);
    expect(rows.some((r) => r.kind === "fold")).toBe(false);
    expect(rows).toHaveLength(9);
  });

  test("folded rows keep their numbers so they can be expanded in place", () => {
    const old = nums(40);
    const next = [...old];
    next[39] = "Z";
    const r = ok(old.join("\n") + "\n", next.join("\n") + "\n");
    const f = r.rows[0]!;
    expect(f.kind).toBe("fold");
    if (f.kind === "fold") {
      expect(f.hidden[0]).toMatchObject({ oldNo: 1, newNo: 1 });
      expect(f.hidden.at(-1)).toMatchObject({ oldNo: f.hidden.length, newNo: f.hidden.length });
    }
  });

  test("a file that is all context folds to one row", () => {
    const rows = fold(Array.from({ length: 50 }, (_, i): Line => ({ kind: "ctx", text: `x${i}`, oldNo: i + 1, newNo: i + 1 })));
    expect(rows).toHaveLength(1);
    expect(rows[0]!.kind).toBe("fold");
  });
});

describe("limits", () => {
  test("too many lines on either side is refused without trying", () => {
    const huge = "x\n".repeat(MAX_LINES_PER_SIDE + 1);
    for (const [a, b] of [[huge, "y\n"], ["y\n", huge], [undefined, huge]] as const) {
      const r = computeDiff(a, b);
      expect(r.status).toBe("unavailable");
      if (r.status === "unavailable") expect(r.reason).toBe("too_many_lines");
    }
  });

  test("a large near-total rewrite gives up quickly instead of hanging", () => {
    const a = Array.from({ length: 6000 }, (_, i) => `a${i}`).join("\n") + "\n";
    const b = Array.from({ length: 6000 }, (_, i) => `b${i}`).join("\n") + "\n";
    const t0 = Date.now();
    const r = computeDiff(a, b);
    expect(Date.now() - t0).toBeLessThan(3000);
    expect(r.status).toBe("unavailable");
    if (r.status === "unavailable") {
      expect(r.reason).toBe("too_different");
      expect([r.oldLines, r.newLines]).toEqual([6000, 6000]);
    }
  });

  test("a big file with a few edits is fine and fast", () => {
    const base = nums(20000);
    const edited = [...base];
    for (let i = 0; i < 300; i++) edited[i * 60] = `EDIT ${i}`;
    const t0 = Date.now();
    const r = computeDiff(base.join("\n") + "\n", edited.join("\n") + "\n");
    expect(Date.now() - t0).toBeLessThan(3000);
    expect(r.status).toBe("ok");
  });

  test("a new file bigger than the row limit is withheld, with its size", () => {
    const r = computeDiff(undefined, "x\n".repeat(MAX_ROWS + 10));
    expect(r.status).toBe("unavailable");
    if (r.status === "unavailable") {
      expect(r.reason).toBe("too_many_rows");
      expect(r.newLines).toBe(MAX_ROWS + 10);
    }
  });

  test("a file exactly at the row limit is shown", () => {
    expect(computeDiff(undefined, "x\n".repeat(MAX_ROWS)).status).toBe("ok");
  });
});

describe("large but simple changes are not mistaken for rewrites", () => {
  test("a new file far over the search limit is all additions, not 'too different'", () => {
    const r = ok(undefined, "x\n".repeat(5000));
    expect([r.added, r.removed]).toEqual([5000, 0]);
  });

  test("a big block inserted into the middle of a file is shown as an insertion", () => {
    const base = nums(3000);
    const block = Array.from({ length: 4000 }, (_, i) => `inserted ${i}`);
    const edited = [...base.slice(0, 1500), ...block, ...base.slice(1500)];
    const r = ok(base.join("\n") + "\n", edited.join("\n") + "\n");
    expect([r.added, r.removed]).toEqual([4000, 0]);
    const adds = lines(r.rows).filter((l) => l.kind === "add");
    expect(adds[0]).toMatchObject({ text: "inserted 0", newNo: 1501, oldNo: null });
    expect(lines(r.rows).filter((l) => l.kind === "ctx").every((l) => l.oldNo !== null && l.newNo !== null)).toBe(true);
  });

  test("a big block removed from the middle is shown as a deletion", () => {
    const edited = nums(3000);
    const block = Array.from({ length: 4000 }, (_, i) => `gone ${i}`);
    const base = [...edited.slice(0, 1500), ...block, ...edited.slice(1500)];
    const r = ok(base.join("\n") + "\n", edited.join("\n") + "\n");
    expect([r.added, r.removed]).toEqual([0, 4000]);
  });

  test("deleting a whole large file is all deletions", () => {
    const r = ok("x\n".repeat(5000), "");
    expect([r.added, r.removed]).toEqual([0, 5000]);
  });

  test("an unchanged head and tail around a real change cost nothing extra", () => {
    const base = nums(15000);
    const edited = [...base];
    edited[7500] = "ONE CHANGE";
    const t0 = Date.now();
    const r = ok(base.join("\n") + "\n", edited.join("\n") + "\n");
    expect(Date.now() - t0).toBeLessThan(1000);
    expect([r.added, r.removed]).toEqual([1, 1]);
  });

  test("numbering is right when the head and tail were peeled off", () => {
    const r = ok("a\nb\nc\nd\ne\n", "a\nb\nX\nd\ne\n");
    expect(lines(r.rows).map((l) => [l.kind, l.text, l.oldNo, l.newNo])).toEqual([
      ["ctx", "a", 1, 1], ["ctx", "b", 2, 2], ["del", "c", 3, null], ["add", "X", null, 3], ["ctx", "d", 4, 4], ["ctx", "e", 5, 5],
    ]);
  });

  test("a head and tail that would overlap are not counted twice", () => {
    const r = ok("a\na\na\n", "a\na\n");
    expect([r.added, r.removed]).toEqual([0, 1]);
    expect(lines(r.rows).length).toBe(3);
  });

  test("a change at the very first and very last line", () => {
    const r = ok("first\nmid\nlast\n", "FIRST\nmid\nLAST\n");
    expect([r.added, r.removed]).toEqual([2, 2]);
  });
});

describe("countLines", () => {
  test("counts like an editor", () => {
    expect(countLines("")).toBe(0);
    expect(countLines("a")).toBe(1);
    expect(countLines("a\n")).toBe(1);
    expect(countLines("a\nb")).toBe(2);
    expect(countLines("a\nb\n")).toBe(2);
    expect(countLines("\n")).toBe(1);
  });
});

describe("inputs are never mutated and the result is stable", () => {
  test("same input, same output", () => {
    const a = "x\ny\nz\n";
    const b = "x\nY\nz\n";
    expect(JSON.stringify(computeDiff(a, b))).toBe(JSON.stringify(computeDiff(a, b)));
  });
});
