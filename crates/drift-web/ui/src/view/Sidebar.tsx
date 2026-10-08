import { useMemo, useState } from "react";
import type { SessionSummary } from "../acp/types";
import { t } from "../strings";

interface Props {
  sessions: readonly SessionSummary[];
  activeId: string | null;
  onSelect(id: string): void;
  onNew(): void;
  onDelete(id: string): void;
  /** Present only when the server uses logins; sign-out is an account action, so it lives here, always in reach. */
  onSignOut?: (() => void) | undefined;
}

export function Sidebar({ sessions, activeId, onSelect, onNew, onDelete, onSignOut }: Props) {
  const [query, setQuery] = useState("");
  const shown = useMemo(() => {
    const q = query.trim().toLowerCase();
    return q ? sessions.filter((s) => s.title.toLowerCase().includes(q) || s.cwd.toLowerCase().includes(q)) : sessions;
  }, [sessions, query]);

  return (
    <nav className="sidebar" aria-label="Sessions">
      <div className="brand">{t.appName}</div>
      <input
        className="search"
        type="search"
        placeholder={t.search}
        aria-label={t.search}
        value={query}
        onChange={(e) => setQuery(e.target.value)}
      />
      <button type="button" className="new" onClick={onNew}>＋ {t.newSession}</button>
      <div className="section">{t.recents}</div>
      <ul className="sessions">
        {shown.length === 0 && <li className="empty">{t.noSessions}</li>}
        {shown.map((s) => (
          <li key={s.id} className={s.id === activeId ? "active" : undefined}>
            <button type="button" className="session" onClick={() => onSelect(s.id)} title={s.cwd} data-session={s.id}>
              {s.title}
            </button>
            <button
              type="button"
              className="del"
              aria-label={`${t.deleteSession}: ${s.title}`}
              onClick={() => { if (confirm(t.confirmDelete)) onDelete(s.id); }}
            >×</button>
          </li>
        ))}
      </ul>
      {onSignOut && (
        <button type="button" className="signout" onClick={onSignOut}>{t.signOut}</button>
      )}
    </nav>
  );
}
