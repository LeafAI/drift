/**
 * A PNG of an element as the page shows it.
 *
 * A copy of the element is drawn inside an SVG `foreignObject` with the page's own style rules, so
 * the browser lays it out as it did on screen. Nothing is fetched and no inline script or style
 * enters the page, which its content security policy would refuse.
 */

const WIDTH = 760;
/** Browsers refuse larger canvases. */
const MAX_SIDE = 16_384;
const MAX_AREA = 120_000_000;

export function captureScale(width: number, height: number, wanted: number): number {
  return Math.min(wanted, MAX_SIDE / width, MAX_SIDE / height, Math.sqrt(MAX_AREA / (width * height)));
}

/**
 * The style rules as they apply to the page now. A media query is answered here: inside the image
 * it would be asked of the image's own size and colour scheme.
 */
export function flattenRules(rules: ArrayLike<CSSRule>, matches: (query: string) => boolean): string {
  return Array.from(rules, (rule) => {
    const media = rule as Partial<CSSMediaRule>;
    if (!media.media || !media.cssRules) return rule.cssText;
    return matches(media.media.mediaText) ? flattenRules(media.cssRules, matches) : "";
  }).join("\n");
}

function pageStyles(): string {
  const matches = (query: string) => window.matchMedia(query).matches;
  return Array.from(document.styleSheets, (sheet) => flattenRules(sheet.cssRules, matches)).join("\n");
}

/** The element in a card of its own, without its buttons and with nothing scrolled out of sight. */
function card(element: Element, label: string): HTMLElement {
  const root = document.createElement("div");
  root.className = "capture";
  const title = document.createElement("div");
  title.className = "capture-label";
  title.textContent = label;
  const copy = element.cloneNode(true) as Element;
  copy.querySelectorAll(".msg-actions, .code-actions, .table-actions").forEach((n) => n.remove());
  // What is drawn may itself be folded, such as a thought.
  if (copy.matches("details")) copy.setAttribute("open", "");
  copy.querySelectorAll("details").forEach((d) => d.setAttribute("open", ""));
  // A part of an answer, such as a code block, keeps the styles that its container gives it.
  const answer = element.parentElement?.closest(".md");
  if (answer) {
    const body = document.createElement("div");
    body.className = answer.className;
    body.append(copy);
    root.append(title, body);
  } else {
    root.append(title, copy);
  }
  return root;
}

function svgOf(root: HTMLElement, height: number, scale: number): string {
  const theme = document.documentElement.dataset.theme;
  const escape = (css: string) => css.replace(/&/g, "&amp;").replace(/</g, "&lt;");
  return (
    `<svg xmlns="http://www.w3.org/2000/svg" width="${WIDTH * scale}" height="${height * scale}" ` +
    `viewBox="0 0 ${WIDTH} ${height}"${theme ? ` data-theme="${theme}"` : ""}>` +
    `<style>${escape(pageStyles())}</style>` +
    `<foreignObject width="${WIDTH}" height="${height}">${new XMLSerializer().serializeToString(root)}</foreignObject></svg>`
  );
}

async function draw(svg: string, width: number, height: number): Promise<Blob> {
  const image = new Image();
  // A `data:` address: the policy allows it, and it does not taint the canvas as `blob:` would.
  image.src = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`;
  await image.decode();
  const canvas = document.createElement("canvas");
  canvas.width = Math.round(width);
  canvas.height = Math.round(height);
  const context = canvas.getContext("2d");
  if (!context) throw new Error("Canvas 2D context unavailable");
  context.drawImage(image, 0, 0, canvas.width, canvas.height);
  return new Promise<Blob>((resolve, reject) =>
    canvas.toBlob((blob) => (blob ? resolve(blob) : reject(new Error("Failed to encode PNG"))), "image/png"),
  );
}

export async function renderElementPng(element: Element, label: string): Promise<Blob> {
  const root = card(element, label);
  // Measured in the page, out of view.
  const host = document.createElement("div");
  host.style.position = "fixed";
  host.style.left = "-10000px";
  host.style.top = "0";
  host.style.width = `${WIDTH}px`;
  host.append(root);
  document.body.append(host);
  try {
    // The copies load anew, and have no size until then.
    await Promise.all(Array.from(root.querySelectorAll("img"), (img) => img.decode().catch(() => {})));
    const height = Math.ceil(root.getBoundingClientRect().height);
    const scale = captureScale(WIDTH, height, Math.min(2, Math.max(1, window.devicePixelRatio || 2)));
    return await draw(svgOf(root, height, scale), WIDTH * scale, height * scale);
  } finally {
    host.remove();
  }
}

function download(blob: Blob, name: string): void {
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = name;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

/** Puts the picture on the clipboard, or saves it as `name` where images cannot be written there. */
export async function copyElementAsPng(element: Element, label: string, name: string): Promise<"copied" | "downloaded"> {
  const picture = renderElementPng(element, label);
  if (navigator.clipboard?.write && typeof ClipboardItem !== "undefined") {
    try {
      // Given unfinished: some browsers only allow a write made at once after the click.
      await navigator.clipboard.write([new ClipboardItem({ "image/png": picture })]);
      return "copied";
    } catch {
      // Refused: save it instead.
    }
  }
  download(await picture, name);
  return "downloaded";
}
