export type PreviewKind = "markdown" | "html" | "image" | "svg" | "csv" | "tsv" | "json";

const MARKDOWN_EXTS = new Set(["md", "markdown", "mdx"]);
const HTML_EXTS = new Set(["html", "htm", "xhtml"]);
const IMAGE_EXTS = new Set(["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "avif"]);
const JSON_EXTS = new Set(["json", "jsonl"]);

function extensionOf(path: string): string {
  const base = path.split(/[\\/]/).pop() ?? path;
  const dot = base.lastIndexOf(".");
  if (dot <= 0 || dot === base.length - 1) return "";
  return base.slice(dot + 1).toLowerCase();
}

export function previewKindFor(path: string, mimeType?: string): PreviewKind | null {
  const ext = extensionOf(path);
  if (MARKDOWN_EXTS.has(ext)) return "markdown";
  if (HTML_EXTS.has(ext)) return "html";
  if (ext === "svg") return "svg";
  if (IMAGE_EXTS.has(ext)) return "image";
  if (ext === "csv") return "csv";
  if (ext === "tsv") return "tsv";
  if (JSON_EXTS.has(ext)) return "json";
  if (mimeType === "image/svg+xml") return "svg";
  if (mimeType?.startsWith("image/")) return "image";
  return null;
}

export function isRasterImageKind(kind: PreviewKind | null): boolean {
  return kind === "image";
}

export interface DelimitedData {
  readonly headers: readonly string[];
  readonly rows: readonly (readonly string[])[];
  readonly truncated: boolean;
}

export function parseDelimited(text: string, delimiter: "," | "\t", maxRows = 500): DelimitedData {
  const records: string[][] = [];
  let row: string[] = [];
  let field = "";
  let inQuotes = false;

  for (let i = 0; i < text.length; i++) {
    const ch = text[i]!;
    if (inQuotes) {
      if (ch === "\"") {
        if (text[i + 1] === "\"") {
          field += "\"";
          i++;
        } else {
          inQuotes = false;
        }
      } else {
        field += ch;
      }
      continue;
    }

    if (ch === "\"" && field.length === 0) {
      inQuotes = true;
    } else if (ch === delimiter) {
      row.push(field);
      field = "";
    } else if (ch === "\r" || ch === "\n") {
      if (ch === "\r" && text[i + 1] === "\n") i++;
      row.push(field);
      records.push(row);
      row = [];
      field = "";
      if (records.length > maxRows + 1) {
        return {
          headers: records[0] ?? [],
          rows: records.slice(1, maxRows + 1),
          truncated: true,
        };
      }
    } else {
      field += ch;
    }
  }

  if (field.length > 0 || row.length > 0) {
    row.push(field);
    records.push(row);
  }

  if (records.length === 0) {
    return { headers: [], rows: [], truncated: false };
  }

  const headers = records[0]!;
  const body = records.slice(1);
  const truncated = body.length > maxRows;
  return {
    headers,
    rows: truncated ? body.slice(0, maxRows) : body,
    truncated,
  };
}

export function formatJsonPreview(text: string): { formatted: string; valid: boolean } {
  const trimmed = text.trim();
  if (!trimmed) return { formatted: text, valid: false };
  try {
    return { formatted: JSON.stringify(JSON.parse(trimmed), null, 2), valid: true };
  } catch {
    // Try JSONL (newline-delimited JSON objects/values).
    const lines = trimmed.split(/\r?\n/).filter((l) => l.trim().length > 0);
    if (lines.length <= 1) return { formatted: text, valid: false };
    try {
      const formattedLines = lines.map((line) => JSON.stringify(JSON.parse(line), null, 2));
      return { formatted: formattedLines.join("\n"), valid: true };
    } catch {
      return { formatted: text, valid: false };
    }
  }
}

export function svgDataUri(svgText: string): string {
  const bytes = new TextEncoder().encode(svgText);
  let bin = "";
  for (let i = 0; i < bytes.length; i++) {
    bin += String.fromCharCode(bytes[i]!);
  }
  return `data:image/svg+xml;base64,${btoa(bin)}`;
}

export type HtmlNode =
  | { readonly kind: "text"; readonly text: string }
  | {
      readonly kind: "el";
      readonly tag: string;
      readonly attrs: Readonly<Record<string, string>>;
      readonly children: readonly HtmlNode[];
    };

const STRIP_CONTENT_TAGS = new Set(["script", "style", "noscript", "template", "svg", "math"]);
const STRIP_TAGS = new Set(["iframe", "object", "embed", "link", "meta", "base", "form", "input", "button", "textarea", "select"]);
const UNWRAP_TAGS = new Set(["html", "head", "body"]);
const VOID_TAGS = new Set(["br", "hr", "img", "col", "wbr"]);
const ALLOWED_TAGS = new Set([
  "h1", "h2", "h3", "h4", "h5", "h6",
  "p", "br", "hr", "wbr",
  "div", "span", "section", "article", "header", "footer", "main", "nav", "aside",
  "ul", "ol", "li", "dl", "dt", "dd",
  "blockquote", "pre", "code", "strong", "b", "em", "i", "u", "s", "del", "ins",
  "mark", "small", "sub", "sup", "kbd", "samp", "var", "abbr", "cite", "q", "time",
  "table", "thead", "tbody", "tfoot", "tr", "th", "td", "caption", "colgroup", "col",
  "a", "img", "figure", "figcaption", "details", "summary",
]);

const GLOBAL_ATTRS = new Set(["title", "colspan", "rowspan", "start", "open"]);

const NAMED_ENTITIES: Readonly<Record<string, string>> = {
  amp: "&",
  lt: "<",
  gt: ">",
  quot: "\"",
  apos: "'",
  nbsp: "\u00a0",
  mdash: "\u2014",
  ndash: "\u2013",
  hellip: "\u2026",
  copy: "\u00a9",
};

function decodeEntities(raw: string): string {
  return raw.replace(/&(#x[0-9a-fA-F]+|#\d+|[a-zA-Z]+);/g, (full, ent: string) => {
    if (ent.startsWith("#x") || ent.startsWith("#X")) {
      const code = Number.parseInt(ent.slice(2), 16);
      return Number.isFinite(code) && code > 0 ? String.fromCodePoint(code) : full;
    }
    if (ent.startsWith("#")) {
      const code = Number.parseInt(ent.slice(1), 10);
      return Number.isFinite(code) && code > 0 ? String.fromCodePoint(code) : full;
    }
    return NAMED_ENTITIES[ent] ?? full;
  });
}

function isSafeHref(url: string): boolean {
  const trimmed = url.trim();
  if (!trimmed) return false;
  if (trimmed.startsWith("#") || trimmed.startsWith("/") || trimmed.startsWith("./") || trimmed.startsWith("../")) {
    return true;
  }
  const colon = trimmed.indexOf(":");
  const slash = trimmed.indexOf("/");
  if (colon === -1 || (slash !== -1 && slash < colon)) return true;
  const scheme = trimmed.slice(0, colon).toLowerCase();
  return scheme === "http" || scheme === "https" || scheme === "mailto";
}

function isSafeImgSrc(url: string): boolean {
  const trimmed = url.trim();
  if (!trimmed) return false;
  const lower = trimmed.toLowerCase();
  return lower.startsWith("https://") || lower.startsWith("http://") || lower.startsWith("data:image/");
}

function parseAttributes(tag: string, rawAttrs: string): Record<string, string> {
  const attrs: Record<string, string> = {};
  const attrRe = /([a-zA-Z_:][a-zA-Z0-9_.:-]*)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g;
  let match: RegExpExecArray | null;
  while ((match = attrRe.exec(rawAttrs)) !== null) {
    const name = match[1]!.toLowerCase();
    if (name.startsWith("on") || name === "style" || name === "srcdoc") continue;
    const rawVal = match[2] ?? match[3] ?? match[4] ?? "";
    const val = decodeEntities(rawVal);
    if (tag === "a" && name === "href") {
      if (isSafeHref(val)) attrs.href = val;
    } else if (tag === "img" && (name === "src" || name === "alt" || name === "width" || name === "height")) {
      if (name === "src") {
        if (isSafeImgSrc(val)) attrs.src = val;
      } else {
        attrs[name] = val;
      }
    } else if (GLOBAL_ATTRS.has(name)) {
      attrs[name] = val;
    }
  }
  return attrs;
}

export function parseHtmlPreview(html: string): { title?: string; nodes: HtmlNode[] } {
  const root: { tag: string; attrs: Record<string, string>; children: HtmlNode[] } = {
    tag: "#root",
    attrs: {},
    children: [],
  };
  const stack = [root];
  let title: string | undefined;
  let i = 0;

  while (i < html.length) {
    const lt = html.indexOf("<", i);
    if (lt === -1) {
      const text = decodeEntities(html.slice(i));
      if (text) stack[stack.length - 1]!.children.push({ kind: "text", text });
      break;
    }

    if (lt > i) {
      const text = decodeEntities(html.slice(i, lt));
      if (text) stack[stack.length - 1]!.children.push({ kind: "text", text });
    }

    // Comments & doctypes
    if (html.startsWith("<!--", lt)) {
      const end = html.indexOf("-->", lt + 4);
      i = end === -1 ? html.length : end + 3;
      continue;
    }
    if (html[lt + 1] === "!" || html[lt + 1] === "?") {
      const end = html.indexOf(">", lt + 2);
      i = end === -1 ? html.length : end + 1;
      continue;
    }

    const gt = findTagClose(html, lt + 1);
    if (gt === -1) {
      const text = decodeEntities(html.slice(lt));
      if (text) stack[stack.length - 1]!.children.push({ kind: "text", text });
      break;
    }

    const inside = html.slice(lt + 1, gt).trim();
    i = gt + 1;
    if (!inside) continue;

    // Closing tag
    if (inside.startsWith("/")) {
      const closeName = inside.slice(1).trim().toLowerCase();
      for (let s = stack.length - 1; s >= 1; s--) {
        if (stack[s]!.tag === closeName) {
          stack.length = s;
          break;
        }
      }
      continue;
    }

    const selfClosing = inside.endsWith("/");
    const body = selfClosing ? inside.slice(0, -1).trim() : inside;
    const spaceIdx = body.search(/\s/);
    const tag = (spaceIdx === -1 ? body : body.slice(0, spaceIdx)).toLowerCase();
    const rawAttrs = spaceIdx === -1 ? "" : body.slice(spaceIdx + 1);

    if (STRIP_CONTENT_TAGS.has(tag)) {
      if (!selfClosing) {
        const closeRe = new RegExp(`</${tag}\\s*>`, "i");
        const rest = html.slice(i);
        const m = closeRe.exec(rest);
        i = m ? i + m.index + m[0].length : html.length;
      }
      continue;
    }

    if (tag === "title" && !selfClosing) {
      const closeIdx = html.slice(i).search(/<\/title\s*>/i);
      if (closeIdx !== -1) {
        const extracted = decodeEntities(html.slice(i, i + closeIdx)).trim();
        if (extracted && !title) title = extracted;
        const closeEnd = html.indexOf(">", i + closeIdx);
        i = closeEnd === -1 ? html.length : closeEnd + 1;
      }
      continue;
    }

    if (STRIP_TAGS.has(tag) || UNWRAP_TAGS.has(tag) || !ALLOWED_TAGS.has(tag)) {
      continue;
    }

    const attrs = parseAttributes(tag, rawAttrs);
    const el: { kind: "el"; tag: string; attrs: Record<string, string>; children: HtmlNode[] } = {
      kind: "el",
      tag,
      attrs,
      children: [],
    };
    stack[stack.length - 1]!.children.push(el);
    if (!selfClosing && !VOID_TAGS.has(tag)) {
      stack.push(el);
    }
  }

  return { ...(title ? { title } : {}), nodes: root.children };
}

function findTagClose(html: string, start: number): number {
  let quote: string | null = null;
  for (let i = start; i < html.length; i++) {
    const ch = html[i]!;
    if (quote) {
      if (ch === quote) quote = null;
    } else if (ch === "\"" || ch === "'") {
      quote = ch;
    } else if (ch === ">") {
      return i;
    }
  }
  return -1;
}
