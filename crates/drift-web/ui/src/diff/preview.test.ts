import { describe, expect, test } from "bun:test";
import {
  formatJsonPreview,
  isRasterImageKind,
  parseDelimited,
  parseHtmlPreview,
  previewKindFor,
  svgDataUri,
} from "./preview";

describe("previewKindFor", () => {
  test("detects supported extensions case-insensitively", () => {
    expect(previewKindFor("docs/README.MD")).toBe("markdown");
    expect(previewKindFor("notes.mdx")).toBe("markdown");
    expect(previewKindFor("index.html")).toBe("html");
    expect(previewKindFor("report.HTM")).toBe("html");
    expect(previewKindFor("logo.svg")).toBe("svg");
    expect(previewKindFor("shot.png")).toBe("image");
    expect(previewKindFor("photo.JPEG")).toBe("image");
    expect(previewKindFor("data.csv")).toBe("csv");
    expect(previewKindFor("data.tsv")).toBe("tsv");
    expect(previewKindFor("config.json")).toBe("json");
    expect(previewKindFor("events.jsonl")).toBe("json");
    expect(previewKindFor("src/main.rs")).toBeNull();
  });

  test("distinguishes raster images from svg", () => {
    expect(isRasterImageKind("image")).toBe(true);
    expect(isRasterImageKind("svg")).toBe(false);
    expect(isRasterImageKind("markdown")).toBe(false);
  });
});

describe("parseDelimited", () => {
  test("parses quoted CSV fields and embedded commas", () => {
    const csv = 'name,role,note\n"Alice, A.",admin,"says ""hi"""\nBob,user,plain\n';
    const res = parseDelimited(csv, ",");
    expect(res.headers).toEqual(["name", "role", "note"]);
    expect(res.rows).toEqual([
      ["Alice, A.", "admin", 'says "hi"'],
      ["Bob", "user", "plain"],
    ]);
    expect(res.truncated).toBe(false);
  });

  test("truncates rows beyond maxRows", () => {
    const csv = "a,b\n1,2\n3,4\n5,6\n";
    const res = parseDelimited(csv, ",", 2);
    expect(res.headers).toEqual(["a", "b"]);
    expect(res.rows).toEqual([
      ["1", "2"],
      ["3", "4"],
    ]);
    expect(res.truncated).toBe(true);
  });
});

describe("formatJsonPreview", () => {
  test("pretty-prints JSON and JSONL", () => {
    expect(formatJsonPreview('{"a":1,"b":[2,3]}')).toEqual({
      formatted: '{\n  "a": 1,\n  "b": [\n    2,\n    3\n  ]\n}',
      valid: true,
    });
    expect(formatJsonPreview('{"a":1}\n{"b":2}')).toEqual({
      formatted: '{\n  "a": 1\n}\n{\n  "b": 2\n}',
      valid: true,
    });
    expect(formatJsonPreview("{bad")).toEqual({ formatted: "{bad", valid: false });
  });
});

describe("svgDataUri", () => {
  test("encodes UTF-8 SVG into base64 data URI", () => {
    const uri = svgDataUri('<svg xmlns="http://www.w3.org/2000/svg"><text>✓</text></svg>');
    expect(uri.startsWith("data:image/svg+xml;base64,")).toBe(true);
  });
});

describe("parseHtmlPreview", () => {
  test("extracts title, preserves safe markup, and strips scripts/handlers", () => {
    const html = `<!doctype html>
<html>
  <head>
    <title>Test &amp; Demo</title>
    <style>body { color: red; }</style>
    <script>alert(1)</script>
  </head>
  <body>
    <h1 onclick="alert(2)">Hello</h1>
    <p>Visit <a href="https://example.com" onmouseover="x()">Example</a> or <a href="javascript:alert(3)">Bad</a>.</p>
    <iframe src="https://evil.com"></iframe>
  </body>
</html>`;
    const parsed = parseHtmlPreview(html);
    expect(parsed.title).toBe("Test & Demo");
    const serialized = JSON.stringify(parsed.nodes);
    expect(serialized).not.toContain("alert");
    expect(serialized).not.toContain("onclick");
    expect(serialized).not.toContain("javascript:");
    expect(serialized).not.toContain("iframe");
    expect(serialized).toContain("https://example.com");
  });
});
