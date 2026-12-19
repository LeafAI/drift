import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import type { PermissionRequest } from "../acp/client";
import { ApprovalDialog } from "./ApprovalDialog";

const options = [
  { optionId: "a1", name: "Allow once", kind: "allow_once" },
  { optionId: "a2", name: "Allow always", kind: "allow_always" },
  { optionId: "r1", name: "Reject once", kind: "reject_once" },
  { optionId: "r2", name: "Reject always", kind: "reject_always" },
] as const;
const request = (over: Partial<PermissionRequest> = {}): PermissionRequest => ({
  approvalId: "approval-1", sessionId: "s", toolCallId: "t",
  title: "Run shell command", toolName: "shell_exec", toolKind: "execute",
  rawInput: { command: "echo hi" }, options: [...options], ...over,
});

function render(request: PermissionRequest, waiting = 0) {
  return renderToStaticMarkup(<ApprovalDialog request={request} waiting={waiting} onAnswer={() => {}} />);
}

describe("approval dialog presentation", () => {
  test("has separate header, scrollable body and always-visible decision footer", () => {
    const html = render(request(), 2);
    expect(html).toContain('class="approval-head"');
    expect(html).toContain('class="approval-body"');
    expect(html).toContain('class="approval-footer"');
    expect(html).toContain("2 more waiting");
    expect(html).toContain("Allow once");
    expect(html).toContain("Reject always");
    expect(html).toContain("Exact request");
  });
  test("long commands begin collapsed but remain in the DOM verbatim", () => {
    const command = "echo start\n" + "printf 'content'\n".repeat(50) + "echo end";
    const html = render(request({ rawInput: { command } }));
    expect(html).toContain('class="cmd collapsed"');
    expect(html).toContain("Expand details");
    expect(html).toContain("echo end");
    expect(html).not.toContain("aria-describedby=");
  });
  test("ask_user answers are neutral and no permission scopes appear", () => {
    const html = render(request({ toolName: "ask_user", title: "Choose a colour", options: [
      { optionId: "red", name: "Red", kind: "allow_once" },
      { optionId: "blue", name: "Blue", kind: "allow_once" },
    ] }));
    expect(html).toContain("Your input is needed");
    expect(html).toContain('class="choices question-choices"');
    expect(html).toContain('class="choice neutral"');
    expect(html).not.toContain("Allow once applies only");
    expect(html).not.toContain("Add a reason for rejection");
    expect(html).toContain("Add a comment");
  });
  test("command text is HTML escaped, never parsed as markup", () => {
    const html = render(request({ rawInput: { command: "echo <script>unsafe</script>" } }));
    expect(html).toContain("&lt;script&gt;");
    expect(html).not.toContain("<script>");
  });
});
