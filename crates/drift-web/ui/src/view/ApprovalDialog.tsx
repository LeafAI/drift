import { useEffect, useId, useRef, useState } from "react";
import type { PermissionOutcome, PermissionRequest } from "../acp/client";
import { viewOf } from "../approval/model";
import { t } from "../strings";

interface Props {
  request: PermissionRequest;
  /** How many other approvals are queued behind this one. */
  waiting: number;
  onAnswer(request: PermissionRequest, outcome: PermissionOutcome): void;
}

/**
 * A modal asking the user to decide.
 *
 * Built so that approving takes a deliberate act:
 * - focus starts on the dialog itself, never on a button, so a stray Enter or
 *   Space while typing in the chat cannot approve anything;
 * - there is no keyboard shortcut for any answer, and Escape does nothing (a
 *   dismissed dialog would have to mean either "allow" or "deny", and silently
 *   choosing for the user is exactly what this dialog exists to prevent);
 * - Tab stays inside the dialog while it is open;
 * - the text of a command is shown exactly as it will run.
 *
 * The page behind it is made inert so it cannot be clicked or typed into.
 */
export function ApprovalDialog({ request, waiting, onAnswer }: Props) {
  const view = viewOf(request);
  const root = useRef<HTMLDivElement>(null);
  const titleId = useId();
  const detailId = useId();
  const [note, setNote] = useState("");

  // Take focus onto the dialog (not a button) and restore it afterwards.
  useEffect(() => {
    const before = document.activeElement as HTMLElement | null;
    root.current?.focus();
    return () => before?.focus?.();
  }, [request.approvalId, request.toolCallId]);

  // A different prompt must not inherit what was typed for the previous one.
  useEffect(() => setNote(""), [request.approvalId, request.toolCallId]);

  const choose = (optionId: string) => {
    const reason = note.trim();
    onAnswer(request, reason ? { outcome: "selected", optionId, reason } : { outcome: "selected", optionId });
  };

  return (
    <div className="scrim">
      <div
        ref={root}
        className={`dialog ${view.kind}${view.risky ? " risky" : ""}`}
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={titleId}
        aria-describedby={view.detail ? detailId : undefined}
        tabIndex={-1}
        data-approval={request.approvalId ?? ""}
        onKeyDown={(e) => {
          // Keep focus inside the dialog.
          if (e.key === "Tab") {
            const items = root.current?.querySelectorAll<HTMLElement>("button:not([disabled]), textarea, input");
            if (!items || items.length === 0) return;
            const first = items[0]!;
            const last = items[items.length - 1]!;
            const active = document.activeElement;
            if (e.shiftKey && (active === first || active === root.current)) { e.preventDefault(); last.focus(); }
            else if (!e.shiftKey && active === last) { e.preventDefault(); first.focus(); }
          }
          // Nothing else is handled: no Enter, Space or Escape shortcut answers.
        }}
      >
        <header>
          <h2 id={titleId}>{view.kind === "question" ? t.questionTitle : t.permissionTitle}</h2>
          {waiting > 0 && <span className="queued">{t.waitingMore(waiting)}</span>}
        </header>

        {view.kind === "question" ? (
          <p className="q">{view.title}</p>
        ) : (
          <>
            <p className="what">{view.title}</p>
            {view.detail && <pre id={detailId} className="cmd">{view.detail}</pre>}
            {view.risky && <p className="risk">{t.riskyNote}</p>}
          </>
        )}

        {view.allowsNote && (
          <label className="note-field">
            <span>{view.kind === "question" ? t.commentLabel : t.reasonLabel}</span>
            <textarea value={note} rows={2} onChange={(e) => setNote(e.target.value)} />
          </label>
        )}

        <div className="choices">
          {view.choices.map((c) => (
            <button key={c.optionId} type="button" className={`choice ${c.tone}`} data-option={c.optionId} onClick={() => choose(c.optionId)}>
              {c.label}
              {c.lasting && <small>{t.lastingNote}</small>}
            </button>
          ))}
        </div>
      </div>
    </div>
  );
}
