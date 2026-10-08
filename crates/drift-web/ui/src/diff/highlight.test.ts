import { describe, expect, test } from "bun:test";
import { highlightLine, languageFor, MAX_HIGHLIGHT_LINE } from "./highlight";

const classes = (line: string, lang: string | null) => highlightLine(line, lang).map((t) => `${t.cls || "-"}:${t.text}`);
const joined = (line: string, lang: string | null) => highlightLine(line, lang).map((t) => t.text).join("");

describe("languageFor", () => {
  test("maps common extensions, case-insensitively", () => {
    for (const [p, l] of [["/a/b.rs", "rust"], ["x.TS", "ts"], ["x.tsx", "ts"], ["a.py", "python"], ["a.json", "json"], ["a.yml", "yaml"], ["Makefile", "shell"], ["/p/Dockerfile", "shell"]] as const) {
      expect(languageFor(p)).toBe(l);
    }
  });
  test("unknown, extensionless and dotfile paths are plain", () => {
    for (const p of ["README", "/a/.gitignore", "a.unknownext", "a.", ""]) expect(languageFor(p)).toBeNull();
  });
});

describe("tokens", () => {
  test("keywords, types, strings, numbers and comments in Rust", () => {
    expect(classes('pub fn open(&self) -> Vec<Order> { 42 } // done', "rust")).toEqual([
      "kw:pub", "-: ", "kw:fn", "-: open(&", "kw:self", "-:) -> ", "ty:Vec", "-:<", "ty:Order", "-:> { ", "num:42", "-: } ", "com:// done",
    ]);
  });

  test("a string keeps its escapes and ends at the matching quote", () => {
    expect(classes('let s = "a \\" b"; x', "rust")).toEqual(["kw:let", "-: s = ", 'str:"a \\" b"', "-:; x"]);
  });

  test("an unterminated string runs to the end of the line", () => {
    expect(classes('say("hello', "ts")).toEqual(["-:say(", 'str:"hello']);
  });

  test("a comment marker inside a string is not a comment", () => {
    expect(classes('"http://x" // real', "ts")).toEqual(['str:"http://x"', "-: ", "com:// real"]);
  });

  test("python and shell use #", () => {
    expect(classes("x = 1  # note", "python")).toEqual(["-:x = ", "num:1", "-:  ", "com:# note"]);
    expect(classes("echo hi # c", "shell")[0]).toBe("kw:echo");
  });

  test("json literals", () => {
    expect(classes('{"a": true, "b": null}', "json")).toEqual(["-:{", 'str:"a"', "-:: ", "kw:true", "-:, ", 'str:"b"', "-:: ", "kw:null", "-:}"]);
  });

  test("a keyword inside a longer identifier is not a keyword", () => {
    expect(classes("fnord iffy", "rust")).toEqual(["-:fnord iffy"]);
  });

  test("an unknown language is one plain run", () => {
    expect(highlightLine("let x = 1;", null)).toEqual([{ text: "let x = 1;", cls: "" }]);
    expect(highlightLine("let x = 1;", "klingon")).toEqual([{ text: "let x = 1;", cls: "" }]);
  });
});

describe("it never loses or invents characters", () => {
  test("the tokens always reassemble to exactly the input", () => {
    const inputs = [
      "", " ", "\t\tindent", "fn main() {}", '"unterminated', "'a' 'b", "// only comment", "# x",
      "é世界 = \"ü\"", "a\\b\\", '"\\', "<script>alert(1)</script>", "x".repeat(100), "1.2.3e4_f32", "😀 let",
    ];
    for (const lang of ["rust", "ts", "python", "shell", "json", "sql", "css", null]) {
      for (const s of inputs) expect(joined(s, lang)).toBe(s);
    }
  });

  test("markup in a line stays as text", () => {
    const toks = highlightLine('<img src=x onerror="alert(1)">', "ts");
    expect(toks.map((t) => t.text).join("")).toBe('<img src=x onerror="alert(1)">');
    expect(toks.every((t) => typeof t.text === "string")).toBe(true);
  });
});

describe("hostile and large input", () => {
  test("a line of a million quotes is linear, not quadratic", () => {
    const t0 = Date.now();
    highlightLine('"'.repeat(MAX_HIGHLIGHT_LINE), "ts");
    highlightLine("\\".repeat(MAX_HIGHLIGHT_LINE), "ts");
    highlightLine("'".repeat(MAX_HIGHLIGHT_LINE) + "\\", "python");
    expect(Date.now() - t0).toBeLessThan(500);
  });

  test("a minified-sized line is returned plain, untouched", () => {
    const long = "var a=1;".repeat(MAX_HIGHLIGHT_LINE);
    expect(highlightLine(long, "ts")).toEqual([{ text: long, cls: "" }]);
  });

  test("a line exactly at the limit is still tokenised", () => {
    const line = "a".repeat(MAX_HIGHLIGHT_LINE - 2) + ' 1';
    expect(highlightLine(line, "ts").some((t) => t.cls === "num")).toBe(true);
  });
});
