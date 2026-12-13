import { expect, test } from "bun:test";
import { readAttachment, validateAttachmentList, MAX_TEXT_BYTES, noAttachments } from "./attachments";
const capabilities = { image: true, embeddedContext: true };
test("encodes an image as a native ACP image block", async () => {
  const file = new File([new Uint8Array([137,80,78,71])], "a.png", {type:"image/png"});
  const attachment = await readAttachment(file, capabilities);
  expect(attachment.block).toEqual({type:"image",data:"iVBORw==",mimeType:"image/png",uri:"attachment:///a.png"});
});
test("embeds UTF-8 text without reading a server path", async () => {
  const attachment = await readAttachment(new File(["hello"], "a note.txt", {type:"text/plain"}), capabilities);
  expect(attachment.block).toEqual({type:"resource",resource:{uri:"attachment:///a%20note.txt",mimeType:"text/plain",text:"hello"}});
  expect(() => validateAttachmentList(Array(9).fill(attachment))).toThrow("8 files");
});
test("rejects unsupported, oversized, and binary documents", async () => {
  await expect(readAttachment(new File(["pdf"], "x.pdf", {type:"application/pdf"}),capabilities)).rejects.toThrow("Unsupported");
  await expect(readAttachment(new File(["x".repeat(MAX_TEXT_BYTES+1)], "big.txt", {type:"text/plain"}),capabilities)).rejects.toThrow("256 KiB");
  await expect(readAttachment(new File(["a\0b"], "a.txt", {type:"text/plain"}),capabilities)).rejects.toThrow("binary");
  await expect(readAttachment(new File(["x"], "a.png", {type:"image/png"}),noAttachments)).rejects.toThrow("does not accept");
});
