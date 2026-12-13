/** Bounded inline ACP content; never sends a local path to the server for it to read. */
export const MAX_ATTACHMENTS = 8;
export const MAX_IMAGE_BYTES = 4 * 1024 * 1024;
export const MAX_TEXT_BYTES = 256 * 1024;
export const MAX_WIRE_BYTES = 8 * 1024 * 1024;

export interface AttachmentCapabilities {
  readonly image: boolean;
  readonly embeddedContext: boolean;
}
export const noAttachments: AttachmentCapabilities = { image: false, embeddedContext: false };

export type AttachmentBlock =
  | { readonly type: "image"; readonly data: string; readonly mimeType: string; readonly uri: string }
  | { readonly type: "resource"; readonly resource: { readonly uri: string; readonly mimeType: string; readonly text: string } };

export interface Attachment {
  readonly name: string;
  readonly size: number;
  readonly wireBytes: number;
  readonly block: AttachmentBlock;
}

const imageTypes = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);
const textExtensions = /\.(txt|md|markdown|csv|tsv|json|jsonl|xml|yaml|yml|toml|log|ini|conf|py|rs|go|js|ts|jsx|tsx|css|html|sh|sql|c|cpp|h|hpp|java|kt|swift|rb|php)$/i;
const textTypes = new Set(["application/json", "application/xml", "application/yaml", "application/toml", "application/javascript"]);
const encoder = new TextEncoder();

export async function readAttachment(file: File, capabilities: AttachmentCapabilities): Promise<Attachment> {
  const uri = "attachment:///" + encodeURIComponent(file.name);
  const mime = file.type.split(";", 1)[0]!.trim().toLowerCase();
  if (uri.length > 1024) throw new Error("Attachment filename is too long");
  if (imageTypes.has(mime)) {
    if (!capabilities.image) throw new Error("This server does not accept images");
    if (file.size > MAX_IMAGE_BYTES || file.size === 0) throw new Error("Image must be nonempty and at most 4 MiB");
    const bytes = new Uint8Array(await file.arrayBuffer());
    let binary = "";
    for (let i = 0; i < bytes.length; i += 16384) binary += String.fromCharCode(...bytes.subarray(i, i + 16384));
    const data = btoa(binary);
    return { name: file.name, size: file.size, wireBytes: data.length, block: { type: "image", mimeType: mime, uri, data } };
  }
  if (!capabilities.embeddedContext) throw new Error("This server does not accept embedded documents");
  if (!mime.startsWith("text/") && !textTypes.has(mime) && !(mime === "" && textExtensions.test(file.name))) {
    throw new Error("Unsupported file type: attach a PNG, JPEG, WebP, GIF or UTF-8 text document");
  }
  if (file.size > MAX_TEXT_BYTES) throw new Error("Text attachment exceeds 256 KiB");
  const text = new TextDecoder("utf-8", { fatal: true }).decode(await file.arrayBuffer());
  if (text.includes("\0")) throw new Error("Text attachment contains binary data");
  return { name: file.name, size: file.size, wireBytes: encoder.encode(text).length + uri.length, block: { type: "resource", resource: { uri, mimeType: mime || "text/plain", text } } };
}

export function validateAttachmentList(files: readonly Attachment[]): void {
  if (files.length > MAX_ATTACHMENTS) throw new Error("Attach at most 8 files");
  if (files.reduce((size, file) => size + file.wireBytes, 0) > MAX_WIRE_BYTES) throw new Error("Attachments exceed 8 MiB encoded size");
}

export function attachmentSummary(files: readonly Attachment[]): string {
  return files.map(file => "[Attached: " + file.name + "]").join("\n");
}
