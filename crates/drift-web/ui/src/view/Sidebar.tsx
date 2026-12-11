import { useMemo, useState } from "react";
import type { SessionSummary } from "../acp/types";
import { t } from "../strings";

interface Props {
  sessions: readonly SessionSummary[];
  activeId: string | null;
  onSelect(id: string): void;
  onNew(): void;
  onNewWithProvider?(): void;
  onDelete(id: string): void;
  /** Present only when the server uses logins; sign-out is an account action, so it lives here, always in reach. */
  onSignOut?: (() => void) | undefined;
}

export function Sidebar({ sessions, activeId, onSelect, onNew, onNewWithProvider, onDelete, onSignOut }: Props) {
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
      <div className="new-row">
        <button type="button" className="new" onClick={onNew}>＋ {t.newSession}</button>
        {onNewWithProvider && (
          <button
            type="button"
            className="new-provider"
            title={t.newWithProviderTitle}
            aria-label={t.newWithProviderTitle}
            onClick={onNewWithProvider}
          >
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z" />
              <circle cx="12" cy="12" r="3" />
            </svg>
          </button>
        )}
      </div>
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
