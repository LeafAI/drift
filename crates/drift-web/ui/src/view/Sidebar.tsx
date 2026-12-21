import { useEffect, useRef, useMemo, useState, type ReactNode } from "react";
import type { SessionSummary } from "../acp/types";
import type { ThemePreference } from "../lib/theme";
import { FullscreenButton } from "./FullscreenButton";
import { t } from "../strings";
import { primaryNavigation, workspaceNavigation, type NavPage } from "./navigation";

interface Props {
  sessions: readonly SessionSummary[];
  activeId: string | null;
  page: NavPage;
  onNavigate(page: NavPage): void;
  pendingApprovals?: number;
  theme: ThemePreference;
  onThemeChange(theme: ThemePreference): void;
  onSelect(id: string): void;
  onNew(): void;
  onNewWithProvider?(): void;
  onDelete(id: string): void;
  /** Present only when the server uses logins; sign-out is an account action, so it lives here, always in reach. */
  onSignOut?: (() => void) | undefined;
  onCollapse?: (() => void) | undefined;
  /** Shown temporarily on hover: the header button pins it instead. */
  peek?: boolean;
  resizer?: ReactNode;
}

export function Sidebar({ sessions, activeId, page, onNavigate, pendingApprovals = 0, theme, onThemeChange, onSelect, onNew, onNewWithProvider, onDelete, onSignOut, onCollapse, peek, resizer }: Props) {
  const [query, setQuery] = useState("");
  const shown = useMemo(() => {
    const q = query.trim().toLowerCase();
    return q ? sessions.filter((s) => s.title.toLowerCase().includes(q) || s.cwd.toLowerCase().includes(q)) : sessions;
  }, [sessions, query]);
  const list = useRef<HTMLUListElement>(null);
  const [offset, setOffset] = useState(0);
  const [height, setHeight] = useState(720);
  const stride = 36;
  const start = Math.max(0, Math.min(Math.floor(offset / stride) - 8, shown.length - 1));
  const end = Math.min(shown.length, start + Math.ceil(height / stride) + 17);
  useEffect(() => {
    const el = list.current;
    if (!el) return;
    const observer = new ResizeObserver(() => setHeight(el.clientHeight));
    observer.observe(el);
    return () => observer.disconnect();
  }, []);
  useEffect(() => {
    const el = list.current;
    if (!el) return;
    const index = query ? -1 : sessions.findIndex(s => s.id === activeId);
    const top = Math.max(0, index) * stride;
    if (query || top < el.scrollTop || top + stride > el.scrollTop + el.clientHeight) {
      el.scrollTop = top;
      setOffset(el.scrollTop);
    }
  }, [query, activeId]);

  return (
    <nav className="sidebar" aria-label="Sessions">
      <div className="brand">
        <span className="brand-icon" aria-hidden="true">🌊</span>
        <div className="brand-text">
          <span className="brand-name">{t.appName}</span>
          <span className="brand-slogan">{t.appSlogan}</span>
        </div>
        {onSignOut && (
          <button
            type="button"
            className="signout"
            aria-label={t.signOut}
            title={t.signOut}
            onClick={onSignOut}
          >
            <svg
              width="15"
              height="15"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              strokeWidth="2"
              strokeLinecap="round"
              strokeLinejoin="round"
              aria-hidden="true"
            >
              <path d="M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4" />
              <polyline points="16 17 21 12 16 7" />
              <line x1="21" y1="12" x2="9" y2="12" />
            </svg>
          </button>
        )}
        {onCollapse && (
          <button
            type="button"
            className="sidebar-toggle"
            aria-label={peek ? t.pinSidebar : t.collapseSidebar}
            title={peek ? t.pinSidebar : t.collapseSidebar}
            onClick={onCollapse}
          >
            <svg
              width="15"
              height="15"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              strokeWidth="2"
              strokeLinecap="round"
              strokeLinejoin="round"
              aria-hidden="true"
            >
              <rect x="3" y="3" width="18" height="18" rx="2" />
              <line x1="9" y1="3" x2="9" y2="21" />
              <polyline points={peek ? "13 10 15 12 13 14" : "15 10 13 12 15 14"} />
            </svg>
          </button>
        )}
      </div>
      <input name="sidebar-query"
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
      <div className="navigation-sections" aria-label="Workspace navigation">
        <div className="nav-links">
          {primaryNavigation.map((item) => (
            <button type="button" key={item.id} className={`nav-link${page === item.id ? " on" : ""}`}
              aria-current={page === item.id ? "page" : undefined} onClick={() => onNavigate(item.id)}>
              <span className="nav-glyph" aria-hidden="true">{item.icon}</span>
              <span>{item.name}</span>
              {item.id === "sessions" && sessions.length > 0 && <span className="nav-count">{sessions.length}</span>}
              {item.id === "overview" && pendingApprovals > 0 && <span className="nav-count attention">{pendingApprovals}</span>}
            </button>
          ))}
        </div>
        <div className="section">Workspace</div>
        <div className="nav-links">
          {workspaceNavigation.map((item) => (
            <button type="button" key={item.id} className={`nav-link${page === item.id ? " on" : ""}`}
              aria-current={page === item.id ? "page" : undefined} onClick={() => onNavigate(item.id)}>
              <span className="nav-glyph" aria-hidden="true">{item.icon}</span><span>{item.name}</span>
            </button>
          ))}
        </div>
      </div>
      <div className="section">{t.recents}</div>
      <ul className="sessions" ref={list} onScroll={e => setOffset(e.currentTarget.scrollTop)}>
        {start > 0 && <li aria-hidden style={{ flex: "0 0 " + (start * stride - 2) + "px" }} />}
        {shown.length === 0 && <li className="empty">{t.noSessions}</li>}
        {shown.slice(start, end).map((s, i) => (
          <li aria-posinset={start + i + 1} aria-setsize={shown.length} style={{ flex: "0 0 34px" }} key={s.id} className={s.id === activeId ? "active" : undefined}>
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
        {end < shown.length && <li aria-hidden style={{ flex: "0 0 " + ((shown.length - end) * stride - 2) + "px" }} />}
      </ul>
      <div className="sidebar-footer">
        <div className="sidebar-actions">
          <button type="button" className={`nav-link${page === "settings" ? " on" : ""}`}
            aria-current={page === "settings" ? "page" : undefined} onClick={() => onNavigate("settings")}>
            <span className="nav-glyph" aria-hidden="true">⚙</span><span>Settings</span>
          </button>
          <FullscreenButton />
        </div>
        <div className="theme-switch" role="group" aria-label={t.themeLabel}>
          <button
            type="button"
            className={theme === "system" ? "active" : undefined}
            aria-pressed={theme === "system"}
            title={t.themeSystem}
            onClick={() => onThemeChange("system")}
          >
            <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <rect x="2" y="3" width="20" height="14" rx="2" />
              <path d="M8 21h8M12 17v4" />
            </svg>
            <span>{t.themeSystem}</span>
          </button>
          <button
            type="button"
            className={theme === "light" ? "active" : undefined}
            aria-pressed={theme === "light"}
            title={t.themeLight}
            onClick={() => onThemeChange("light")}
          >
            <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <circle cx="12" cy="12" r="4" />
              <path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41" />
            </svg>
            <span>{t.themeLight}</span>
          </button>
          <button
            type="button"
            className={theme === "dark" ? "active" : undefined}
            aria-pressed={theme === "dark"}
            title={t.themeDark}
            onClick={() => onThemeChange("dark")}
          >
            <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z" />
            </svg>
            <span>{t.themeDark}</span>
          </button>
        </div>
      </div>
      {resizer}
    </nav>
  );
}

/** The collapsed desktop sidebar: navigation as icons only. */
export function SidebarRail({ page, pendingApprovals, onExpand, onNew, onNavigate, onHover }: {
  page: NavPage;
  pendingApprovals: number;
  onExpand(): void;
  onNew(): void;
  onNavigate(page: NavPage): void;
  onHover(over: boolean): void;
}) {
  const item = (label: string, icon: string, onClick: () => void, on = false, attention = false) => (
    <button type="button" key={label} className={`rail-btn${on ? " on" : ""}${attention ? " attention" : ""}`}
      aria-label={label} title={label} aria-current={on ? "page" : undefined} onClick={onClick}>
      <span aria-hidden="true">{icon}</span>
    </button>
  );
  return (
    <nav className="sidebar-rail" aria-label="Sessions"
      onPointerEnter={(e) => { if (e.pointerType === "mouse") onHover(true); }}
      onPointerLeave={() => onHover(false)}
      onClickCapture={() => onHover(false)}>
      {item(t.expandSidebar, "»", onExpand)}
      {item(t.newSession, "＋", onNew)}
      {[...primaryNavigation, ...workspaceNavigation].map((n) =>
        item(n.name, n.icon, () => onNavigate(n.id), page === n.id, n.id === "overview" && pendingApprovals > 0))}
      {item("Settings", "⚙", () => onNavigate("settings"), page === "settings")}
    </nav>
  );
}
