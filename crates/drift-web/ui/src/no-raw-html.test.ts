import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";

/**
 * Model output and file contents reach this page. The defence is that they only
 * ever become React text nodes and attributes we choose, so no code path may
 * turn a string into markup. This makes that a checked property of the source
 * rather than a habit: it fails the moment any of these appears in real code.
 */
const FORBIDDEN: Array<[RegExp, string]> = [
  [/dangerouslySetInnerHTML/, "dangerouslySetInnerHTML"],
  [/\.innerHTML\s*[=+]/, "assigning innerHTML"],
  [/\.outerHTML\s*[=+]/, "assigning outerHTML"],
  [/insertAdjacentHTML/, "insertAdjacentHTML"],
  [/document\.write\s*\(/, "document.write"],
  [/\beval\s*\(/, "eval"],
  [/new\s+Function\s*\(/, "new Function"],
  [/setTimeout\s*\(\s*["'`]/, "setTimeout with a string"],
  [/setInterval\s*\(\s*["'`]/, "setInterval with a string"],
  [/\.srcdoc\s*=/, "assigning iframe srcdoc"],
  [/createContextualFragment/, "createContextualFragment"],
  [/DOMParser/, "DOMParser"],
];

function sources(dir: string): string[] {
  return readdirSync(dir).flatMap((name) => {
    const p = join(dir, name);
    if (statSync(p).isDirectory()) return sources(p);
    return /\.(ts|tsx)$/.test(name) && !/\.test\.ts$/.test(name) ? [p] : [];
  });
}

/** The file with comments and string-literal-free prose removed, so documentation can name what it forbids. */
function code(text: string): string {
  return text
    .replace(/\/\*[\s\S]*?\*\//g, "")
    .replace(/(^|[^:])\/\/.*$/gm, "$1");
}

describe("no code path turns a string into markup", () => {
  const files = sources(join(import.meta.dir));
  test("there are source files to check", () => expect(files.length).toBeGreaterThan(10));

  for (const [pattern, what] of FORBIDDEN) {
    test(`none uses ${what}`, () => {
      const hits = files.filter((f) => pattern.test(code(readFileSync(f, "utf8"))));
      expect(hits).toEqual([]);
    });
  }

  test("the check itself can fire (a deliberately bad snippet is detected)", () => {
    const bad = "el.innerHTML = userText; <div dangerouslySetInnerHTML={{ __html: x }} />";
    expect(FORBIDDEN.some(([p]) => p.test(code(bad)))).toBe(true);
  });

  test("a mention in a comment is not mistaken for use", () => {
    const doc = "/* never use dangerouslySetInnerHTML */\n// or eval(x)\nconst ok = 1;";
    expect(FORBIDDEN.some(([p]) => p.test(code(doc)))).toBe(false);
  });
});
