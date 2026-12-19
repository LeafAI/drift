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
  const [commandExpanded, setCommandExpanded] = useState(false);
  const [reasonExpanded, setReasonExpanded] = useState(false);
  const longCommand = view.detail.length > 450 || view.detail.split("\n").length > 8;

  // Take focus onto the dialog (not a button) and restore it afterwards.
  useEffect(() => {
    const before = document.activeElement as HTMLElement | null;
    root.current?.focus();
    return () => before?.focus?.();
  }, [request.approvalId, request.toolCallId]);

  // A different prompt must not inherit what was typed for the previous one.
  useEffect(() => {
    setNote("");
    setCommandExpanded(false);
    setReasonExpanded(false);
  }, [request.approvalId, request.toolCallId]);

  const choose = (optionId: string) => {
    const reason = note.trim();
    const selected = view.choices.find((choice) => choice.optionId === optionId);
    // Only a question or a rejected permission should forward the note.
    const includeReason = view.kind === "question" || selected?.tone === "deny";
    onAnswer(request, includeReason && reason ? { outcome: "selected", optionId, reason } : { outcome: "selected", optionId });
  };

  return (
    <div className="scrim">
      <div
        ref={root}
        className={`dialog approval ${view.kind}${view.risky ? " risky" : ""}`}
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={titleId}
        aria-describedby={view.detail && !longCommand ? detailId : undefined}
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
        <header className="approval-head">
          <div className="approval-heading">
            <span className="approval-eyebrow">{view.kind === "question" ? t.questionTitle : t.permissionTitle}</span>
            <h2 id={titleId}>{view.kind === "question" ? t.questionHeading : t.permissionHeading}</h2>
          </div>
          {waiting > 0 && <span className="queued">{t.waitingMore(waiting)}</span>}
        </header>

        <div className="approval-body">
          {view.kind === "question" ? (
            <p className="q">{view.title}</p>
          ) : (
            <>
              <p className="what">{view.title}</p>
              {view.tool && <div className="approval-tool">{view.tool}</div>}
              {view.risky && <p className="risk" role="note">{t.riskyNote}</p>}
              {view.detail && (
                <section className="approval-command" aria-label={t.requestDetails}>
                  <div className="approval-command-head">
                    <span>{t.requestDetails}</span>
                    {longCommand && (
                      <button type="button" className="approval-text-action" aria-expanded={commandExpanded}
                        aria-controls={detailId} onClick={() => setCommandExpanded(!commandExpanded)}>
                        {commandExpanded ? t.collapseDetails : t.expandDetails}
                      </button>
                    )}
                  </div>
                  <pre id={detailId} className={`cmd${longCommand && !commandExpanded ? " collapsed" : ""}`}>{view.detail}</pre>
                </section>
              )}
            </>
          )}

          {view.allowsNote && (view.kind === "question" || reasonExpanded) && (
            <label className="note-field">
              <span>{view.kind === "question" ? t.commentLabel : t.reasonLabel}</span>
              <textarea name="approval-dialog-note" value={note} rows={2} onChange={(e) => setNote(e.target.value)} />
            </label>
          )}
        </div>

        <footer className="approval-footer">
          {view.kind === "permission" && view.allowsNote && !reasonExpanded && (
            <button type="button" className="approval-text-action approval-reason-toggle" onClick={() => setReasonExpanded(true)}>
              {t.addRejectionReason}
            </button>
          )}
          <div className={`choices${view.kind === "question" ? " question-choices" : " permission-choices"}`}>
            {view.choices.map((c) => (
              <button key={c.optionId} type="button" className={`choice ${c.tone}${c.lasting ? " lasting" : ""}`}
                data-option={c.optionId} onClick={() => choose(c.optionId)}>
                <span>{c.label}</span>
                {c.lasting && <small>{t.lastingNote}</small>}
              </button>
            ))}
          </div>
          {view.kind === "permission" && <p className="approval-scope-hint">{t.permissionScopeHint}</p>}
        </footer>
      </div>
    </div>
  );
}
