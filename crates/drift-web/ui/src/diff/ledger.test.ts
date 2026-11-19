import { describe, expect, test } from "bun:test";
import type { ToolContent } from "../acp/types";
import type { ToolRecord } from "../store/model";
import { buildLedger, cumulativeDiff, displayPath, editDiff, splitPath } from "./ledger";

let n = 0;
function tool(content: ToolContent[], over: Partial<ToolRecord> = {}): ToolRecord {
  const id = over.id ?? `t${++n}`;
  return { id, title: "file_edit", toolKind: "edit", status: "completed", content, startedAt: 0, ...over };
}
const diff = (path: string, oldText: string | undefined, newText: string): ToolContent =>
  oldText === undefined ? { type: "diff", path, newText } : { type: "diff", path, oldText, newText };
const ledgerOf = (...tools: ToolRecord[]) =>
  buildLedger(tools.map((t) => t.id), Object.fromEntries(tools.map((t) => [t.id, t])));

describe("files a script wrote", () => {
  test("an edit made inside a code_exec script is in the ledger like any other, in order", () => {
    const script = tool([], { id: "s", title: "code_exec", toolKind: "other" });
    const inner = tool([diff("/p/a", "1\n", "2\n")], { id: "s.1", parentId: "s" });
    const later = tool([diff("/p/a", "2\n", "3\n")]);
    const l = ledgerOf(script, inner, later);
    expect(l.files).toHaveLength(1);
    expect(l.files[0]!.edits.map((e) => e.toolId)).toEqual(["s.1", later.id]);
    expect(l.files[0]!.gaps ?? []).toEqual([]);
  });

  test("the script call itself adds no entry, so a change is never counted twice", () => {
    const script = tool([], { id: "s", title: "code_exec", toolKind: "other" });
    const inner = tool([diff("/p/a", undefined, "x\n")], { id: "s.1", parentId: "s" });
    expect(ledgerOf(script, inner).files.flatMap((f) => f.edits)).toHaveLength(1);
  });
});

describe("grouping", () => {
  test("edits to one file are one entry, in order", () => {
    const l = ledgerOf(tool([diff("/p/a", "1\n", "2\n")]), tool([diff("/p/a", "2\n", "3\n")]));
    expect(l.files).toHaveLength(1);
    expect(l.files[0]!.edits.map((e) => e.newText)).toEqual(["2\n", "3\n"]);
    expect(l.files[0]!.edits.map((e) => e.seq)).toEqual([0, 1]);
  });

  test("different files are different entries, ordered by when they were last touched", () => {
    const l = ledgerOf(
      tool([diff("/p/a", "x\n", "y\n")]),
      tool([diff("/p/b", "x\n", "y\n")]),
      tool([diff("/p/a", "y\n", "z\n")]),
    );
    expect(l.files.map((f) => f.path)).toEqual(["/p/b", "/p/a"]);
  });

  test("a tool with no diff contributes nothing", () => {
    expect(ledgerOf(tool([{ type: "text", text: "ok" }])).files).toEqual([]);
  });

  test("a failed call changed nothing, so it is not in the ledger", () => {
    expect(ledgerOf(tool([diff("/p/a", "1\n", "2\n")], { status: "failed" })).files).toEqual([]);
  });

  test("a call still running is shown (its diff arrives with its completion)", () => {
    expect(ledgerOf(tool([diff("/p/a", "1\n", "2\n")], { status: "in_progress" })).files).toHaveLength(1);
  });

  test("one call that touched two files yields two entries", () => {
    const l = ledgerOf(tool([diff("/p/a", "1\n", "2\n"), diff("/p/b", "1\n", "2\n")]));
    expect(l.files.map((f) => f.path).sort()).toEqual(["/p/a", "/p/b"]);
  });

  test("tool ids missing from the records are skipped, not fatal", () => {
    expect(buildLedger(["ghost"], {}).files).toEqual([]);
  });
});

describe("created files", () => {
  test("a file whose first edit has no old text was created", () => {
    expect(ledgerOf(tool([diff("/p/new", undefined, "hi\n")])).files[0]!.created).toBe(true);
  });
  test("a file that existed was not", () => {
    expect(ledgerOf(tool([diff("/p/old", "a\n", "b\n")])).files[0]!.created).toBe(false);
  });
});

describe("the cumulative diff", () => {
  test("is the first 'before' against the last 'after', not a sum of the pieces", () => {
    const l = ledgerOf(
      tool([diff("/p/a", "one\n", "two\n")]),
      tool([diff("/p/a", "two\n", "three\n")]),
    );
    const d = cumulativeDiff(l.files[0]!);
    expect(d.cumulative?.status).toBe("ok");
    // one -> three: a single line replaced, not two replacements.
    expect([d.added, d.removed]).toEqual([1, 1]);
    if (d.cumulative?.status === "ok") {
      const texts = d.cumulative.rows.flatMap((r) => (r.kind === "fold" ? [] : [r.text]));
      expect(texts).toEqual(["one", "three"]);
    }
  });

  test("an edit that is later undone nets out to nothing", () => {
    const l = ledgerOf(tool([diff("/p/a", "x\n", "y\n")]), tool([diff("/p/a", "y\n", "x\n")]));
    const d = cumulativeDiff(l.files[0]!);
    expect(d.cumulative?.status === "ok" && d.cumulative.identical).toBe(true);
    expect([d.added, d.removed]).toEqual([0, 0]);
  });

  test("a created file is all additions", () => {
    const d = cumulativeDiff(ledgerOf(tool([diff("/p/n", undefined, "a\nb\n")])).files[0]!);
    expect([d.added, d.removed]).toEqual([2, 0]);
  });

  test("a created file edited afterwards is still shown as created, with its final content", () => {
    const l = ledgerOf(tool([diff("/p/n", undefined, "a\n")]), tool([diff("/p/n", "a\n", "a\nb\n")]));
    const d = cumulativeDiff(l.files[0]!);
    expect(l.files[0]!.created).toBe(true);
    expect([d.added, d.removed]).toEqual([2, 0]);
  });

  test("a single edit's own diff matches its before and after", () => {
    const e = ledgerOf(tool([diff("/p/a", "a\n", "b\n")])).files[0]!.edits[0]!;
    const r = editDiff(e);
    expect(r.status === "ok" && [r.added, r.removed]).toEqual([1, 1]);
  });
});

describe("chains and gaps", () => {
  test("edits that follow on from each other have no gap", () => {
    const l = ledgerOf(tool([diff("/p/a", "1\n", "2\n")]), tool([diff("/p/a", "2\n", "3\n")]), tool([diff("/p/a", "3\n", "4\n")]));
    expect(l.files[0]!.gaps).toEqual([]);
  });

  test("something else changed the file between two edits: the gap is reported", () => {
    // Edit 1 left "2"; edit 2 saw "SOMETHING ELSE" -- a shell command or the user intervened.
    const l = ledgerOf(tool([diff("/p/a", "1\n", "2\n")]), tool([diff("/p/a", "SOMETHING ELSE\n", "3\n")]));
    expect(l.files[0]!.gaps).toEqual([{ after: 0 }]);
  });

  test("a file recreated after being deleted is a gap", () => {
    const l = ledgerOf(tool([diff("/p/a", "1\n", "2\n")]), tool([diff("/p/a", undefined, "fresh\n")]));
    expect(l.files[0]!.gaps).toEqual([{ after: 0 }]);
  });

  test("every break in a long history is found", () => {
    const l = ledgerOf(
      tool([diff("/p/a", "1\n", "2\n")]),
      tool([diff("/p/a", "X\n", "3\n")]),
      tool([diff("/p/a", "3\n", "4\n")]),
      tool([diff("/p/a", "Y\n", "5\n")]),
    );
    expect(l.files[0]!.gaps).toEqual([{ after: 0 }, { after: 2 }]);
  });

  test("whitespace-only differences still count as a break (the text must match exactly)", () => {
    const l = ledgerOf(tool([diff("/p/a", "1\n", "2\n")]), tool([diff("/p/a", "2", "3\n")]));
    expect(l.files[0]!.gaps).toEqual([{ after: 0 }]);
  });
});

describe("changes the server withheld", () => {
  const withheld = (path: string): Partial<ToolRecord> => ({ truncation: { path, oldBytes: 10, newBytes: 300_000 } });

  test("a too-large change is listed, with its sizes, even though there is no text", () => {
    const l = ledgerOf(tool([], withheld("/p/big")));
    expect(l.files).toHaveLength(1);
    expect(l.files[0]!.edits).toEqual([]);
    expect(l.files[0]!.withheld[0]).toMatchObject({ oldBytes: 10, newBytes: 300_000 });
    const d = cumulativeDiff(l.files[0]!);
    expect(d.cumulative).toBeNull();
  });

  test("a withheld change between two visible edits breaks the chain there", () => {
    const l = ledgerOf(
      tool([diff("/p/a", "1\n", "2\n")]),
      tool([], withheld("/p/a")),
      tool([diff("/p/a", "2\n", "3\n")]),
    );
    expect(l.files[0]!.gaps).toEqual([{ after: 0 }]);
  });

  test("a withheld change after the last visible edit is a gap at the end", () => {
    const l = ledgerOf(tool([diff("/p/a", "1\n", "2\n")]), tool([], withheld("/p/a")));
    expect(l.files[0]!.gaps).toEqual([{ after: 0 }]);
  });

  test("a withheld change before the first visible edit adds no gap", () => {
    const l = ledgerOf(tool([], withheld("/p/a")), tool([diff("/p/a", "2\n", "3\n")]));
    expect(l.files[0]!.gaps).toEqual([]);
  });
});

describe("paths", () => {
  test("splitPath", () => {
    expect(splitPath("/a/b/c.rs")).toEqual({ dir: "/a/b", name: "c.rs" });
    expect(splitPath("c.rs")).toEqual({ dir: "", name: "c.rs" });
    expect(splitPath("/c.rs")).toEqual({ dir: "", name: "c.rs" });
  });
  test("displayPath makes a path relative only when it is inside the base", () => {
    expect(displayPath("/w/p/a.rs", "/w/p")).toBe("a.rs");
    expect(displayPath("/w/p/a.rs", "/w/p/")).toBe("a.rs");
    expect(displayPath("/w/pp/a.rs", "/w/p")).toBe("/w/pp/a.rs"); // not a prefix by directory
    expect(displayPath("/other/a.rs", "/w/p")).toBe("/other/a.rs");
    expect(displayPath("/w/p/a.rs", "")).toBe("/w/p/a.rs");
  });
});
