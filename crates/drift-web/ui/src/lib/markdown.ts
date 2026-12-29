/**
 * Model output -> a small tree of safe nodes.
 *
 * This is a security boundary: the text comes from a model that may have read a
 * hostile web page or file, and it is shown to someone who can approve shell
 * commands. So the rules are strict and positive:
 *
 * - The parser (marked) only *tokenises*. Its HTML renderer is never used; no
 *   string of HTML is ever produced or injected. The result is a tree of nodes
 *   that React renders as elements, so there is no `dangerouslySetInnerHTML`
 *   anywhere to get wrong.
 * - Raw HTML in the markdown is shown as literal text, never interpreted.
 * - Only a short allowlist of node kinds exists. Anything else becomes text.
 * - A link keeps its target only for `http:`, `https:` and `mailto:`; every
 *   other scheme (`javascript:`, `data:`, `vbscript:`, `file:`, anything
 *   obfuscated) is dropped and the link degrades to plain text.
 * - A remote image is not loaded (it is a tracking beacon and a way to leak what
 *   the model has read, in its address); it becomes a link. Only a picture that is
 *   in the message itself, or a file that the server reads from the project, is
 *   shown.
 * - Depth and size are capped so a pathological message cannot hang the page.
 *
 * The strict CSP is the second, independent defence; neither relies on the other.
 */

import { lexer, type Token, type Tokens } from "marked";

export type Inline =
  | { readonly t: "text"; readonly text: string }
  | { readonly t: "strong"; readonly children: readonly Inline[] }
  | { readonly t: "em"; readonly children: readonly Inline[] }
  | { readonly t: "del"; readonly children: readonly Inline[] }
  | { readonly t: "code"; readonly text: string }
  | { readonly t: "br" }
  | { readonly t: "image"; readonly alt: string; readonly src: ImageSource }
  | { readonly t: "link"; readonly href: string; readonly children: readonly Inline[] };

/** A `data:` address that is safe to show, or the path of a file for the server to read. */
export type ImageSource = { readonly data: string } | { readonly file: string };

export type Block =
  | { readonly t: "p"; readonly children: readonly Inline[] }
  | { readonly t: "h"; readonly level: 1 | 2 | 3 | 4 | 5 | 6; readonly children: readonly Inline[] }
  | { readonly t: "code"; readonly lang: string; readonly text: string }
  | { readonly t: "quote"; readonly children: readonly Block[] }
  | { readonly t: "list"; readonly ordered: boolean; readonly start: number; readonly items: readonly (readonly Block[])[] }
  | { readonly t: "table"; readonly head: readonly (readonly Inline[])[]; readonly rows: readonly (readonly (readonly Inline[])[])[]; readonly source: string }
  | { readonly t: "hr" };

/** Messages longer than this are cut (the rest is shown as one plain note). */
export const MAX_MARKDOWN_CHARS = 200_000;
const MAX_DEPTH = 12;
const SAFE_SCHEMES = new Set(["http:", "https:", "mailto:"]);

/**
 * `href` if it is safe to navigate to, otherwise `null`.
 *
 * Decided with the platform URL parser, not a regex: it is the same algorithm a
 * browser applies when the link is clicked, so it agrees with the browser about
 * what an obfuscated scheme really is. It already drops tabs and newlines inside
 * a scheme and ignores leading whitespace and control characters, so
 * `java\tscript:` and ` javascript:` come out as `javascript:` and are refused;
 * zero-width and other odd characters make it throw, and those are refused too.
 * The string returned is the parser's *normalised* form, never the original, so
 * what is put in the page is exactly what was checked.
 *
 * A relative URL has no scheme and is refused: the page has no routes a
 * model-written link should reach.
 */
export function safeHref(href: string): string | null {
  let url: URL;
  try {
    url = new URL(href);
  } catch {
    return null;
  }
  if (!SAFE_SCHEMES.has(url.protocol)) return null;
  // Credentials in a URL are a phishing tool ("https://bank.com@evil.example").
  if (url.username || url.password) return null;
  return url.href;
}

/** Pictures beyond this many in one message stay text: each is a file to read. */
export const MAX_IMAGES = 20;
let imagesLeft = 0;

/** Where a picture comes from, or `null` if it is not one to show. */
export function imageSource(href: string): ImageSource | null {
  // No SVG here: in a message it could only be there to be looked at by a person who trusts it.
  if (/^data:image\/(png|jpeg|gif|webp);base64,[A-Za-z0-9+/]+={0,2}$/.test(href)) return { data: href };
  // Any scheme, a Windows drive among them, and `//host`.
  if (/^[a-z][a-z0-9+.-]*:/i.test(href) || /^[\\/]{2}/.test(href)) return null;
  let file: string;
  try {
    file = decodeURIComponent(href);
  } catch {
    return null;
  }
  if (/[\x00-\x1f]/.test(file)) return null;
  return /\.(png|jpe?g|gif|webp|bmp|avif|svg)$/i.test(file) ? { file } : null;
}

function text(t: string): Inline {
  return { t: "text", text: t };
}

function inline(tokens: readonly Token[] | undefined, depth: number): Inline[] {
  if (!tokens) return [];
  if (depth > MAX_DEPTH) return [text(tokens.map((x) => ("raw" in x ? x.raw : "")).join(""))];
  const out: Inline[] = [];
  for (const tok of tokens) {
    switch (tok.type) {
      case "text":
      case "escape": {
        const tt = tok as Tokens.Text;
        // A `text` token can itself hold nested inline tokens (in list items).
        if (tt.tokens && tt.tokens.length > 0) out.push(...inline(tt.tokens, depth + 1));
        else out.push(text(decodeEntities(tt.text)));
        break;
      }
      case "strong":
        out.push({ t: "strong", children: inline((tok as Tokens.Strong).tokens, depth + 1) });
        break;
      case "em":
        out.push({ t: "em", children: inline((tok as Tokens.Em).tokens, depth + 1) });
        break;
      case "del":
        out.push({ t: "del", children: inline((tok as Tokens.Del).tokens, depth + 1) });
        break;
      case "codespan":
        out.push({ t: "code", text: decodeEntities((tok as Tokens.Codespan).text) });
        break;
      case "br":
        out.push({ t: "br" });
        break;
      case "link": {
        const l = tok as Tokens.Link;
        const href = safeHref(l.href);
        const kids = inline(l.tokens, depth + 1);
        // An unsafe link keeps its words but loses its destination.
        out.push(href ? { t: "link", href, children: kids } : { t: "text", text: kids.map(plain).join("") || l.text });
        break;
      }
      case "image": {
        const img = tok as Tokens.Image;
        const alt = decodeEntities(img.text);
        const src = imageSource(img.href);
        const said = text(`[image: ${alt || "no description"}]`);
        const href = src ? null : safeHref(img.href);
        if (src && imagesLeft > 0) {
          imagesLeft--;
          out.push({ t: "image", alt, src });
        } else {
          out.push(href ? { t: "link", href, children: [said] } : said);
        }
        break;
      }
      case "html":
      case "tag":
        // Raw HTML is shown, never interpreted.
        out.push(text((tok as Tokens.HTML).raw));
        break;
      default:
        out.push(text("raw" in tok ? String(tok.raw) : ""));
    }
  }
  return out;
}

/** marked HTML-escapes text it tokenises; the tree holds real characters. */
function decodeEntities(s: string): string {
  return s
    .replace(/&lt;/g, "<")
    .replace(/&gt;/g, ">")
    .replace(/&quot;/g, '"')
    .replace(/&#39;/g, "'")
    .replace(/&amp;/g, "&");
}

export function plain(node: Inline): string {
  switch (node.t) {
    case "text":
    case "code":
      return node.text;
    case "br":
      return "\n";
    case "image":
      return node.alt;
    default:
      return node.children.map(plain).join("");
  }
}

function blocks(tokens: readonly Token[], depth: number): Block[] {
  if (depth > MAX_DEPTH) return [{ t: "p", children: [text(tokens.map((x) => ("raw" in x ? x.raw : "")).join(""))] }];
  const out: Block[] = [];
  for (const tok of tokens) {
    switch (tok.type) {
      case "space":
        break;
      case "paragraph":
        out.push({ t: "p", children: inline((tok as Tokens.Paragraph).tokens, depth + 1) });
        break;
      case "text": {
        // A bare `text` block (inside a tight list item).
        const tt = tok as Tokens.Text;
        out.push({ t: "p", children: tt.tokens ? inline(tt.tokens, depth + 1) : [text(decodeEntities(tt.text))] });
        break;
      }
      case "heading": {
        const h = tok as Tokens.Heading;
        out.push({ t: "h", level: Math.min(6, Math.max(1, h.depth)) as 1 | 2 | 3 | 4 | 5 | 6, children: inline(h.tokens, depth + 1) });
        break;
      }
      case "code": {
        const c = tok as Tokens.Code;
        // The language names a highlighter and is never put in markup; keep it to a safe word.
        const lang = (c.lang ?? "").trim().split(/\s+/)[0]!.replace(/[^A-Za-z0-9_+#.-]/g, "").slice(0, 24);
        out.push({ t: "code", lang, text: c.text });
        break;
      }
      case "blockquote":
        out.push({ t: "quote", children: blocks((tok as Tokens.Blockquote).tokens, depth + 1) });
        break;
      case "list": {
        const l = tok as Tokens.List;
        out.push({
          t: "list",
          ordered: l.ordered,
          start: typeof l.start === "number" ? l.start : 1,
          items: l.items.map((it) => blocks(it.tokens, depth + 1)),
        });
        break;
      }
      case "table": {
        const tb = tok as Tokens.Table;
        out.push({
          t: "table",
          head: tb.header.map((c) => inline(c.tokens, depth + 1)),
          rows: tb.rows.map((r) => r.map((c) => inline(c.tokens, depth + 1))),
          source: tb.raw.trimEnd(),
        });
        break;
      }
      case "hr":
        out.push({ t: "hr" });
        break;
      case "html":
        out.push({ t: "p", children: [text((tok as Tokens.HTML).raw.trimEnd())] });
        break;
      default:
        out.push({ t: "p", children: [text("raw" in tok ? String(tok.raw) : "")] });
    }
  }
  return out;
}

/** Parses markdown into safe nodes. Never throws: a parser failure yields the raw text. */
export function renderMarkdown(source: string): Block[] {
  const capped = source.length > MAX_MARKDOWN_CHARS ? source.slice(0, MAX_MARKDOWN_CHARS) : source;
  imagesLeft = MAX_IMAGES;
  try {
    const out = blocks(lexer(capped, { gfm: true, breaks: false }), 0);
    if (source.length > MAX_MARKDOWN_CHARS) {
      out.push({ t: "p", children: [text(`… (${source.length - MAX_MARKDOWN_CHARS} more characters not shown)`)] });
    }
    return out;
  } catch {
    return [{ t: "p", children: [text(capped)] }];
  }
}
