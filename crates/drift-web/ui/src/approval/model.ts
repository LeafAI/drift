/**
 * What an approval dialog should show, decided from the request alone.
 *
 * Pure, so the rules that matter for safety are testable without a browser:
 *
 * - A *question* (`ask_user`) and a *permission* are told apart by the tool name
 *   drift attaches, never by option kinds. drift marks every question option
 *   `allow_once`, so a dialog that coloured by kind would present "Red" and
 *   "Blue" as green "Allow" buttons.
 * - Nothing is ever pre-selected, defaulted or answered by a timer or a key:
 *   the dialog only reports what the user explicitly chose.
 * - Danger is shown from what the call would *do* (the command, the path), not
 *   from how the model described it.
 */

import type { PermissionOption, PermissionRequest } from "../acp/client";
import { preview } from "../view/format";

export type Tone = "allow" | "deny" | "neutral";

export interface ChoiceView {
  readonly optionId: string;
  readonly label: string;
  readonly tone: Tone;
  /** An answer that applies beyond this one call ("always"). */
  readonly lasting: boolean;
}

export interface ApprovalView {
  readonly kind: "permission" | "question";
  readonly title: string;
  /** What the call would do, as readable text; empty for a question. */
  readonly detail: string;
  /** The tool the permission is for (`shell_exec`), empty for a question. */
  readonly tool: string;
  readonly choices: readonly ChoiceView[];
  /** A permission can carry a typed reason with a rejection; a question can carry a comment. */
  readonly allowsNote: boolean;
  /** Whether this call can change things outside the conversation. */
  readonly risky: boolean;
}

const QUESTION_TOOL = "ask_user";

/** Tools whose calls run commands or change the machine, shown with extra weight. */
const RISKY_KINDS = new Set(["execute", "edit", "delete", "move"]);

function toneOf(option: PermissionOption, isQuestion: boolean): Tone {
  // A question's options are answers, not verdicts: never colour them as allow/deny.
  if (isQuestion) return "neutral";
  switch (option.kind) {
    case "allow_once":
    case "allow_always":
      return "allow";
    case "reject_once":
    case "reject_always":
      return "deny";
    default:
      return "neutral";
  }
}

export function viewOf(request: PermissionRequest): ApprovalView {
  const isQuestion = request.toolName === QUESTION_TOOL;
  const choices = request.options.map((o): ChoiceView => ({
    optionId: o.optionId,
    label: o.name,
    tone: toneOf(o, isQuestion),
    lasting: !isQuestion && (o.kind === "allow_always" || o.kind === "reject_always"),
  }));

  if (isQuestion) {
    return { kind: "question", title: request.title, detail: "", tool: "", choices, allowsNote: true, risky: false };
  }
  return {
    kind: "permission",
    title: request.title,
    detail: describeInput(request.rawInput),
    tool: request.toolName || request.toolKind,
    choices,
    allowsNote: choices.some((c) => c.tone === "deny"),
    risky: RISKY_KINDS.has(request.toolKind),
  };
}

/**
 * The call's input as readable text. A command is shown as the command itself,
 * not as JSON, because that is the thing being approved.
 */
export function describeInput(input: unknown): string {
  if (input === undefined || input === null) return "";
  if (typeof input === "object" && !Array.isArray(input)) {
    const o = input as Record<string, unknown>;
    if (typeof o.command === "string") {
      const cwd = typeof o.cwd === "string" && o.cwd ? `  (in ${o.cwd})` : "";
      return `${o.command}${cwd}`;
    }
    if (typeof o.path === "string" && Object.keys(o).length <= 3) {
      const rest = Object.entries(o).filter(([k]) => k !== "path");
      return rest.length === 0 ? o.path : `${o.path}\n${preview(Object.fromEntries(rest), 1000)}`;
    }
    if (typeof o.url === "string") return o.url;
  }
  return preview(input, 2000);
}

/** The label to show a settled approval to a person ("answered elsewhere"). */
export function settledText(outcome: "answered" | "cancelled" | "expired" | "dismissed", optionLabel?: string): string {
  switch (outcome) {
    case "answered":
      return optionLabel ? `Answered on another device: ${optionLabel}` : "Answered on another device";
    case "cancelled":
      return "The request was cancelled";
    case "expired":
      return "The request timed out and was denied";
    case "dismissed":
      return "The request was dismissed";
  }
}

/** Whether `a` and `b` are the same prompt (a re-sent copy), by approval id. */
export function sameApproval(a: PermissionRequest, b: PermissionRequest): boolean {
  return a.approvalId !== null && a.approvalId === b.approvalId;
}
