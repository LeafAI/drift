import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import type { Attachment } from "../lib/attachments";
import { AttachmentChip } from "./AttachmentChip";

const chip = (block: Attachment["block"]) =>
  renderToStaticMarkup(<AttachmentChip file={{ name: "a.png", size: 1, wireBytes: 4, block }} disabled={false} onRemove={() => {}} />);

describe("AttachmentChip", () => {
  test("shows a picture", () => {
    expect(chip({ type: "image", mimeType: "image/png", data: "AAAA", uri: "attachment:///a.png" })).toContain('src="data:image/png;base64,AAAA"');
  });

  test("shows only the name of a document", () => {
    const html = chip({ type: "resource", resource: { uri: "attachment:///a.txt", mimeType: "text/plain", text: "<img src=x>" } });
    expect(html).not.toContain("<img");
    expect(html).toContain("a.png");
  });
});
