import type { Attachment } from "../lib/attachments";

/** A file that will be sent with the next message. A picture shows itself; `data:` is what the page's policy allows. */
export function AttachmentChip({ file, disabled, onRemove }: { file: Attachment; disabled: boolean; onRemove(): void }) {
  const { block } = file;
  return (
    <span className="attachment-chip" title={file.name}>
      {block.type === "image" && <img className="attachment-thumb" src={`data:${block.mimeType};base64,${block.data}`} alt="" />}
      <span>{file.name}</span>
      <button type="button" aria-label={"Remove " + file.name} disabled={disabled} onClick={onRemove}>×</button>
    </span>
  );
}
