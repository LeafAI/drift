import type { Controller, Notice } from "../store/controller";
import { t } from "../strings";

export function Notices({ notices, controller }: { notices: readonly Notice[]; controller: Controller }) {
  if (notices.length === 0) return null;
  return (
    <div className="notices" role="status" aria-live="polite">
      {notices.map((n) => (
        <div key={n.id} className={`notice ${n.tone}`}>
          <span>{n.text}</span>
          <button type="button" aria-label={t.dismissNotice} onClick={() => controller.dismissNotice(n.id)}>×</button>
        </div>
      ))}
    </div>
  );
}
