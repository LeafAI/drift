/** Pure helpers for copying messages as plain text or rendered PNG images. */

export type MessageBlock =
  | { kind: "text"; text: string }
  | { kind: "code"; lang: string; text: string };

/** Split markdown-ish message text into plain paragraphs and fenced code blocks. */
export function splitMessageBlocks(source: string): MessageBlock[] {
  const blocks: MessageBlock[] = [];
  const fence = /```([^\n`]*)\n?([\s\S]*?)```/g;
  let last = 0;
  for (const match of source.matchAll(fence)) {
    const start = match.index ?? 0;
    if (start > last) {
      const text = source.slice(last, start).replace(/^\n+|\n+$/g, "");
      if (text.trim()) blocks.push({ kind: "text", text });
    }
    const lang = (match[1] ?? "").trim();
    const text = (match[2] ?? "").replace(/\n$/, "");
    blocks.push({ kind: "code", lang, text });
    last = start + match[0].length;
  }
  if (last < source.length) {
    const text = source.slice(last).replace(/^\n+|\n+$/g, "");
    if (text.trim()) blocks.push({ kind: "text", text });
  }
  if (blocks.length === 0 && source.trim()) {
    blocks.push({ kind: "text", text: source.trim() });
  }
  return blocks;
}

/** Word-wrap a single line to fit maxWidth using the supplied character/text measurer. */
export function wrapLine(
  line: string,
  maxWidth: number,
  measure: (text: string) => number,
): string[] {
  if (!line) return [""];
  if (measure(line) <= maxWidth) return [line];

  const out: string[] = [];
  let current = "";
  // Tokenize keeping whitespace so spaces and CJK runs wrap naturally.
  const tokens = line.match(/\s+|[^\s]+/g) ?? [line];
  for (const token of tokens) {
    const candidate = current + token;
    if (measure(candidate) <= maxWidth) {
      current = candidate;
      continue;
    }
    if (current) out.push(current.trimEnd());
    const trimmed = current ? token.trimStart() : token;
    if (!trimmed) {
      current = "";
      continue;
    }
    if (measure(trimmed) <= maxWidth) {
      current = trimmed;
      continue;
    }
    // Hard-break long tokens (URLs, hashes, CJK runs without spaces).
    current = "";
    for (const ch of trimmed) {
      const next = current + ch;
      if (current && measure(next) > maxWidth) {
        out.push(current);
        current = ch;
      } else {
        current = next;
      }
    }
  }
  if (current) out.push(current.trimEnd());
  return out.length ? out : [""];
}

export async function copyTextToClipboard(text: string): Promise<boolean> {
  if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // Fall through to legacy textarea copy.
    }
  }
  if (typeof document === "undefined") return false;
  try {
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    ta.style.pointerEvents = "none";
    document.body.appendChild(ta);
    ta.select();
    const ok = document.execCommand("copy");
    document.body.removeChild(ta);
    return ok;
  } catch {
    return false;
  }
}

interface ThemeColors {
  bg: string;
  panel: string;
  codeBg: string;
  line: string;
  text: string;
  muted: string;
  accent: string;
  user: string;
}

function readThemeColors(): ThemeColors {
  const styles = getComputedStyle(document.documentElement);
  const get = (name: string, fallback: string) => styles.getPropertyValue(name).trim() || fallback;
  return {
    bg: get("--bg", "#ffffff"),
    panel: get("--panel", "#f7f6f3"),
    codeBg: get("--code-bg", "#f4f3ef"),
    line: get("--line", "#e6e4df"),
    text: get("--text", "#18181b"),
    muted: get("--muted", "#71717a"),
    accent: get("--accent", "#c85a32"),
    user: get("--user", "#f0eee9"),
  };
}

function drawRoundedRect(
  ctx: CanvasRenderingContext2D,
  x: number,
  y: number,
  w: number,
  h: number,
  r: number,
) {
  ctx.beginPath();
  ctx.moveTo(x + r, y);
  ctx.arcTo(x + w, y, x + w, y + h, r);
  ctx.arcTo(x + w, y + h, x, y + h, r);
  ctx.arcTo(x, y + h, x, y, r);
  ctx.arcTo(x, y, x + w, y, r);
  ctx.closePath();
}

export async function renderMessagePng(
  text: string,
  role: "user" | "assistant",
  label?: string,
): Promise<Blob> {
  const colors = readThemeColors();
  const scale = Math.min(2, Math.max(1, window.devicePixelRatio || 2));
  const width = 760;
  const outerPad = 24;
  const cardPadX = 22;
  const cardPadY = 18;
  const contentWidth = width - outerPad * 2 - cardPadX * 2;
  const bodyFont = '15px system-ui, -apple-system, "Segoe UI", "PingFang SC", "Hiragino Sans GB", "Microsoft YaHei", sans-serif';
  const codeFont = '13px ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace';
  const metaFont = '600 11px system-ui, -apple-system, "Segoe UI", sans-serif';
  const bodyLineH = 23;
  const codeLineH = 20;
  const blockGap = 12;
  const headerH = 22;

  const measureCanvas = document.createElement("canvas");
  const mctx = measureCanvas.getContext("2d");
  if (!mctx) throw new Error("Canvas 2D context unavailable");

  const blocks = splitMessageBlocks(text);
  type LayoutBlock =
    | { kind: "text"; lines: string[]; y: number; h: number }
    | { kind: "code"; lang: string; lines: string[]; y: number; h: number };

  const laidOut: LayoutBlock[] = [];
  let cursorY = outerPad + cardPadY + headerH;

  for (let i = 0; i < blocks.length; i++) {
    const b = blocks[i]!;
    if (i > 0) cursorY += blockGap;
    if (b.kind === "text") {
      mctx.font = bodyFont;
      const lines: string[] = [];
      for (const raw of b.text.split("\n")) {
        lines.push(...wrapLine(raw, contentWidth, (s) => mctx.measureText(s).width));
      }
      const h = lines.length * bodyLineH;
      laidOut.push({ kind: "text", lines, y: cursorY, h });
      cursorY += h;
    } else {
      mctx.font = codeFont;
      const codeInnerW = contentWidth - 24;
      const lines: string[] = [];
      for (const raw of b.text.split("\n")) {
        lines.push(...wrapLine(raw, codeInnerW, (s) => mctx.measureText(s).width));
      }
      const h = lines.length * codeLineH + 20;
      laidOut.push({ kind: "code", lang: b.lang, lines, y: cursorY, h });
      cursorY += h;
    }
  }

  const height = Math.max(120, Math.ceil(cursorY + cardPadY + outerPad));
  const canvas = document.createElement("canvas");
  canvas.width = Math.round(width * scale);
  canvas.height = Math.round(height * scale);
  const ctx = canvas.getContext("2d");
  if (!ctx) throw new Error("Canvas 2D context unavailable");

  ctx.scale(scale, scale);

  // Outer background
  ctx.fillStyle = colors.bg;
  ctx.fillRect(0, 0, width, height);

  // Card
  const cardX = outerPad;
  const cardY = outerPad;
  const cardW = width - outerPad * 2;
  const cardH = height - outerPad * 2;
  drawRoundedRect(ctx, cardX, cardY, cardW, cardH, 14);
  ctx.fillStyle = role === "user" ? colors.user : colors.panel;
  ctx.fill();
  ctx.strokeStyle = colors.line;
  ctx.lineWidth = 1;
  ctx.stroke();

  // Header label
  ctx.font = metaFont;
  ctx.fillStyle = role === "assistant" ? colors.accent : colors.muted;
  ctx.textBaseline = "top";
  ctx.fillText((label ?? (role === "user" ? "YOU" : "DRIFT")).toUpperCase(), cardX + cardPadX, cardY + cardPadY);

  // Blocks
  for (const b of laidOut) {
    if (b.kind === "text") {
      ctx.font = bodyFont;
      ctx.fillStyle = colors.text;
      b.lines.forEach((line, idx) => {
        ctx.fillText(line, cardX + cardPadX, b.y + idx * bodyLineH);
      });
    } else {
      drawRoundedRect(ctx, cardX + cardPadX, b.y, contentWidth, b.h, 8);
      ctx.fillStyle = colors.codeBg;
      ctx.fill();
      ctx.strokeStyle = colors.line;
      ctx.lineWidth = 1;
      ctx.stroke();
      ctx.font = codeFont;
      ctx.fillStyle = colors.text;
      b.lines.forEach((line, idx) => {
        ctx.fillText(line, cardX + cardPadX + 12, b.y + 10 + idx * codeLineH);
      });
    }
  }

  return await new Promise<Blob>((resolve, reject) => {
    canvas.toBlob((blob) => {
      if (blob) resolve(blob);
      else reject(new Error("Failed to encode PNG"));
    }, "image/png");
  });
}

export async function copyMessageAsPng(
  text: string,
  role: "user" | "assistant",
  label?: string,
): Promise<"copied" | "downloaded"> {
  const blob = await renderMessagePng(text, role, label);
  if (
    typeof navigator !== "undefined" &&
    navigator.clipboard?.write &&
    typeof ClipboardItem !== "undefined"
  ) {
    try {
      await navigator.clipboard.write([new ClipboardItem({ "image/png": blob })]);
      return "copied";
    } catch {
      // Fall back to downloading the PNG when image clipboard writes are blocked.
    }
  }
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = `drift-${role}-message.png`;
  document.body.appendChild(a);
  a.click();
  document.body.removeChild(a);
  setTimeout(() => URL.revokeObjectURL(url), 1000);
  return "downloaded";
}
