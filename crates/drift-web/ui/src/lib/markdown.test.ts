import { describe, expect, test } from "bun:test";
import { imageSource, MAX_IMAGES, MAX_MARKDOWN_CHARS, plain, renderMarkdown, safeHref, type Block, type Inline } from "./markdown";

const first = (md: string): Block => renderMarkdown(md)[0]!;
const inlines = (md: string): readonly Inline[] => (first(md) as Extract<Block, { t: "p" }>).children;

/** Every node anywhere in a tree, flattened, so a test can assert on all of it. */
function walk(blocks: readonly Block[]): Array<Block | Inline> {
  const out: Array<Block | Inline> = [];
  const inl = (n: Inline) => { out.push(n); if ("children" in n) n.children.forEach(inl); };
  const blk = (b: Block) => {
    out.push(b);
    switch (b.t) {
      case "p": case "h": b.children.forEach(inl); break;
      case "quote": b.children.forEach(blk); break;
      case "list": b.items.forEach((it) => it.forEach(blk)); break;
      case "table": b.head.forEach((c) => c.forEach(inl)); b.rows.forEach((r) => r.forEach((c) => c.forEach(inl))); break;
    }
  };
  blocks.forEach(blk);
  return out;
}
const links = (md: string) => walk(renderMarkdown(md)).filter((n): n is Extract<Inline, { t: "link" }> => n.t === "link");

describe("formatting", () => {
  test("paragraphs, emphasis, code and line breaks", () => {
    const i = inlines("Hello **bold** and *it* and `code` and ~~gone~~");
    expect(i.map((n) => n.t)).toEqual(["text", "strong", "text", "em", "text", "code", "text", "del"]);
    expect(plain(i[1]!)).toBe("bold");
    expect(i[5]).toEqual({ t: "code", text: "code" });
    expect(inlines("a  \nb").map((n) => n.t)).toEqual(["text", "br", "text"]);
  });

  test("headings keep their level", () => {
    expect(first("### Title")).toMatchObject({ t: "h", level: 3 });
  });

  test("lists keep order, nesting and their start number", () => {
    const l = first("3. a\n4. b\n   - nested") as Extract<Block, { t: "list" }>;
    expect(l).toMatchObject({ t: "list", ordered: true, start: 3 });
    expect(l.items).toHaveLength(2);
    expect(l.items[1]!.some((b) => b.t === "list")).toBe(true);
  });

  test("a table keeps its source, to be copied", () => {
    const md = "| a | b |\n|---|:-:|\n| `1` | **2** |";
    expect((first(`${md}\n\nafter`) as Extract<Block, { t: "table" }>).source).toBe(md);
  });

  test("tables, quotes and rules", () => {
    const t = first("| a | b |\n|---|---|\n| 1 | 2 |") as Extract<Block, { t: "table" }>;
    expect(t.head.map((c) => c.map(plain).join(""))).toEqual(["a", "b"]);
    expect(t.rows[0]!.map((c) => c.map(plain).join(""))).toEqual(["1", "2"]);
    expect(first("> quoted")).toMatchObject({ t: "quote" });
    expect(first("---")).toEqual({ t: "hr" });
  });

  test("a fenced block keeps its code verbatim, including characters markdown would otherwise eat", () => {
    const c = first("```rust\nlet x = a < b && c > d; // <b>not bold</b>\n```") as Extract<Block, { t: "code" }>;
    expect(c).toEqual({ t: "code", lang: "rust", text: "let x = a < b && c > d; // <b>not bold</b>" });
  });

  test("entities in text are real characters in the tree, not double-escaped", () => {
    expect(plain(inlines("a & b < c > d \"q\" 'r'")[0]!)).toBe("a & b < c > d \"q\" 'r'");
    expect((inlines("`a < b`")[0] as any).text).toBe("a < b");
  });
});

describe("raw HTML is never interpreted", () => {
  const nodeTags = (md: string) => new Set(walk(renderMarkdown(md)).map((n) => n.t));
  const ALLOWED = new Set(["p", "h", "code", "quote", "list", "table", "hr", "text", "strong", "em", "del", "br", "link", "image"]);

  test("script and event-handler markup is plain text", () => {
    for (const md of [
      "<script>alert(1)</script>",
      "<img src=x onerror=alert(1)>",
      "text <b onmouseover=alert(1)>hover</b> text",
      "<iframe src=//evil></iframe>",
      "<svg/onload=alert(1)>",
      "<a href=\"javascript:alert(1)\">x</a>",
      "<style>*{display:none}</style>",
      "<form action=//evil><input name=pw></form>",
    ]) {
      const tree = renderMarkdown(md);
      for (const tag of nodeTags(md)) expect(ALLOWED.has(tag as string)).toBe(true);
      const shown = walk(tree).map((n) => ("text" in n ? n.text : "")).join("");
      expect(shown.length).toBeGreaterThan(0);
      // The markup survives only as characters to be displayed.
      expect(shown).toMatch(/[<]/);
    }
  });

  test("the tree contains only allowlisted node kinds, whatever the input", () => {
    const nasty = "<div>x</div>\n\n<!-- c -->\n\n[a](javascript:1)\n\n![i](http://x/y)\n\n<details><summary>s</summary></details>";
    for (const n of walk(renderMarkdown(nasty))) expect(ALLOWED.has(n.t)).toBe(true);
  });
});

describe("links", () => {
  test("http, https and mailto links keep their destination", () => {
    for (const href of ["http://example.com/a?b=1#c", "https://example.com", "mailto:a@example.com"]) {
      const l = links(`[go](${href})`);
      expect(l).toHaveLength(1);
      expect(l[0]!.href).toBe(new URL(href).href);
    }
  });

  test("dangerous schemes lose the link but keep the words", () => {
    for (const bad of [
      "javascript:alert(1)", "JAVASCRIPT:alert(1)", "JaVaScRiPt:alert(1)",
      "data:text/html,<script>alert(1)</script>", "vbscript:msgbox(1)", "file:///etc/passwd",
      "blob:https://x/y", "ftp://example.com/f", "about:blank", "chrome://settings",
    ]) {
      const md = `[click me](${bad})`;
      expect(links(md)).toHaveLength(0);
      expect(plain(inlines(md)[0]!)).toBe("click me");
    }
  });

  test("scheme obfuscation does not get past the parser", () => {
    for (const bad of [
      "java\tscript:alert(1)", "java\nscript:alert(1)", " javascript:alert(1)", "\u0001javascript:alert(1)",
      "jav&#x09;ascript:alert(1)", "\u200bjavascript:alert(1)", "javascript\u0000:alert(1)",
      "&#106;avascript:alert(1)", "javascript&colon;alert(1)",
    ]) {
      expect(safeHref(bad)).toBeNull();
    }
  });

  test("what is emitted is the parser's normalised URL, not the original string", () => {
    // If the original were returned, whatever the parser tolerated but a
    // consumer might not would pass straight through.
    expect(safeHref("HTTPS://Example.COM")).toBe("https://example.com/");
    expect(safeHref("http://example.com/a b")).toBe("http://example.com/a%20b");
    expect(safeHref("ht\ttps://example.com")).toBe("https://example.com/");
  });

  test("relative and scheme-less targets are refused", () => {
    for (const bad of ["/admin", "../x", "//evil.example/x", "#frag", "?q=1", "example.com", ""]) {
      expect(safeHref(bad)).toBeNull();
    }
  });

  test("credentials in a URL are refused (the 'bank.com@evil' trick)", () => {
    expect(safeHref("https://bank.com@evil.example/")).toBeNull();
    expect(safeHref("https://user:pw@example.com/")).toBeNull();
  });

  test("a bare URL is linked only if it is safe", () => {
    expect(links("see https://example.com now")).toHaveLength(1);
  });
});

describe("images", () => {
  const images = (md: string) => walk(renderMarkdown(md)).filter((n): n is Extract<Inline, { t: "image" }> => n.t === "image");

  test("a file of the project and a bitmap in the message are shown", () => {
    expect(images("![a chart](out/my%20chart.png)")).toEqual([{ t: "image", alt: "a chart", src: { file: "out/my chart.png" } }]);
    expect(images("![](/abs/x.SVG)")[0]!.src).toEqual({ file: "/abs/x.SVG" });
    const data = "data:image/png;base64,iVBORw0KGgo=";
    expect(images(`![dot](${data})`)[0]!.src).toEqual({ data });
  });

  test("a remote image is not loaded: it becomes a link", () => {
    const md = "![a cat](https://tracker.example/pixel.gif)";
    expect(images(md)).toHaveLength(0);
    expect(links(md)[0]!.href).toBe("https://tracker.example/pixel.gif");
    expect(plain(inlines(md)[0]!)).toBe("[image: a cat]");
  });

  test("nothing else is an image", () => {
    for (const href of [
      "//evil.example/x.png", "\\\\\\\\evil\\\\x.png", "javascript:alert(1)//x.png", "file:///etc/x.png", "blob:x.png", "C:/x.png",
      "data:image/svg+xml;base64,PHN2Zz4=", "data:text/html;base64,PHA+", "data:image/png,x", "data:image/png;base64,a\"b",
      "notes.txt", ".env", "%E0%A4%A.png", "a%00.png",
    ]) {
      expect(imageSource(href)).toBeNull();
      expect(images(`![x](<${href}>)`)).toHaveLength(0);
    }
  });

  test("a message full of images reads a limited number of files", () => {
    expect(images("![x](a.png) ".repeat(MAX_IMAGES + 5))).toHaveLength(MAX_IMAGES);
    expect(images("![x](a.png)")).toHaveLength(1);
  });

  test("an image with no alt text still says it was an image", () => {
    expect(plain(inlines("![](http://x/y)")[0]!)).toBe("[image: no description]");
  });
});

describe("code-block language", () => {
  test("is reduced to a harmless token", () => {
    for (const [md, want] of [
      ["```rust\nx\n```", "rust"], ["```c++ extra words\nx\n```", "c++"],
      ["```\"><script>alert(1)</script>\nx\n```", "scriptalert1script"], ["```\nx\n```", ""],
    ] as const) {
      expect((first(md) as any).lang).toBe(want);
    }
    expect(((first("```" + "a".repeat(100) + "\nx\n```")) as any).lang.length).toBeLessThanOrEqual(24);
  });
});

describe("resource limits", () => {
  const textLength = (blocks: readonly Block[]) =>
    walk(blocks).reduce((n, node) => n + ("text" in node ? node.text.length : 0), 0);

  test("a huge message is actually cut, and says so", () => {
    const tree = renderMarkdown("a".repeat(MAX_MARKDOWN_CHARS + 5000));
    // Without the cut the whole 205 000 characters would be in the tree.
    expect(textLength(tree)).toBeLessThan(MAX_MARKDOWN_CHARS + 200);
    const last = tree.at(-1) as Extract<Block, { t: "p" }>;
    expect(plain(last.children[0]!)).toContain("5000 more characters");
  });

  test("a message at the limit is shown whole, with no note", () => {
    const tree = renderMarkdown("b".repeat(MAX_MARKDOWN_CHARS));
    expect(textLength(tree)).toBe(MAX_MARKDOWN_CHARS);
    expect(JSON.stringify(tree)).not.toContain("more characters");
  });

  test("block nesting is capped, so a deep quote cannot overflow the renderer's stack", () => {
    const depth = (b: Block): number =>
      b.t === "quote" ? 1 + Math.max(0, ...b.children.map(depth))
      : b.t === "list" ? 1 + Math.max(0, ...b.items.flat().map(depth))
      : 1;
    for (const md of [">".repeat(3000) + " x", Array.from({ length: 300 }, (_, i) => " ".repeat(i * 2) + "- x").join("\n")]) {
      expect(Math.max(0, ...renderMarkdown(md).map(depth))).toBeLessThanOrEqual(16);
    }
  });

  test("deep nesting terminates quickly", () => {
    const start = Date.now();
    renderMarkdown(">".repeat(3000) + " x");
    renderMarkdown("*".repeat(2000) + "x" + "*".repeat(2000));
    expect(Date.now() - start).toBeLessThan(5000);
  });

  test("pathological patterns do not hang the page", () => {
    const start = Date.now();
    for (const md of ["[".repeat(5000), "`".repeat(5000), "_".repeat(5000), "| a ".repeat(2000) + "\n" + "|-".repeat(2000), "<".repeat(5000), "!".repeat(5000) + "[]("]) {
      renderMarkdown(md);
    }
    expect(Date.now() - start).toBeLessThan(5000);
  });

  test("empty and whitespace-only input is fine", () => {
    expect(renderMarkdown("")).toEqual([]);
    expect(renderMarkdown("  \n\n  ")).toEqual([]);
  });
});
