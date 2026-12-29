import { isSpeechSupported, loadSpeechEnabled, saveSpeechEnabled, unlockSpeech } from "../lib/tts";
import { useEffect, useMemo, useRef, useState } from "react";
import { useAttention } from "../lib/attention";
import type { Controller } from "../store/controller";
import {
  clampPanelWidth,
  clampSidebarWidth,
  makeSessionLayout,
  MAX_LAYOUT_COLS,
  MAX_LAYOUT_ROWS,
  layoutCapacity,
  layoutDims,
  loadPanelWidth,
  loadSessionLayout,
  loadGridLayout,
  loadSidebarCollapsed,
  loadSidebarWidth,
  PANEL_DEFAULT,
  PANEL_MAX,
  PANEL_MIN,
  savePanelWidth,
  saveSessionLayout,
  saveSidebarCollapsed,
  saveSidebarWidth,
  type SessionLayout,
  SIDEBAR_DEFAULT,
  SIDEBAR_MAX,
  SIDEBAR_MIN,
  visibleSessionIds,
} from "../lib/layout";
import { useTheme } from "../lib/theme";
import { t } from "../strings";
import { formatTokens } from "./format";
import { useCompactLayout, useStore, useVisibleViewport } from "./hooks";
import { ApprovalDialog } from "./ApprovalDialog";
import { Chat } from "./Chat";
import { Composer } from "./Composer";
import { DiffPanel, useLedger } from "./DiffPanel";
import { LoginView } from "./LoginView";
import { Notices } from "./Notices";
import { ProviderDialog } from "./ProviderDialog";
import { ProjectCreateDialog } from "./ProjectCreateDialog";
import { ProjectEditDialog } from "./ProjectEditDialog";
import { ProjectConfigDialog } from "./ProjectConfigDialog";
import { ProjectImportDialog } from "./ProjectImportDialog";
import { ProjectFolderDialog } from "./ProjectFolderDialog";
import { ResizeHandle } from "./ResizeHandle";
import { Sidebar, SidebarRail } from "./Sidebar";
import { WorkspacePage } from "./WorkspacePage";
import type { ProjectRecord } from "../acp/client";
import { pageFromSearch, type NavPage } from "./navigation";

function Banner({ controller }: { controller: Controller }) {
  const { status } = useStore(controller.store);
  switch (status.kind) {
    case "connected":
      return null;
    case "connecting":
      return <div className="banner">{t.connecting}</div>;
    case "reconnecting":
      return <div className="banner warn">{t.reconnecting(status.attempt)} <button type="button" onClick={() => controller.retryNow()}>{t.retryNow}</button></div>;
    case "unauthorized":
      return <div className="banner error">{t.unauthorized} <button type="button" onClick={() => controller.retryNow()}>{t.retryNow}</button></div>;
    case "login_required":
      return null; // the sign-in form replaces the whole page
    case "failed":
      return <div className="banner error">{status.message}</div>;
  }
}

export function App({ controller }: { controller: Controller }) {
  const { app, attachmentCapabilities, status, error, approvals, notices, loginEnabled, providers, sessionProviders } = useStore(controller.store);
  const session = app.activeId ? app.open[app.activeId] : undefined;
  const connected = status.kind === "connected";
  const commands = useMemo(() => session?.commands ?? [], [session?.commands]);
  const userHistory = useMemo(() => {
    const out: string[] = [];
    for (const it of session?.items ?? []) {
      if (it.kind === "user" && it.text && out[out.length - 1] !== it.text) out.push(it.text);
    }
    return out;
  }, [session?.items]);
  const compact = useCompactLayout();
  useVisibleViewport();
  // Keep the changes panel closed on page load, regardless of changed files.
  // Users can open it explicitly with either Changes control.
  const [desktopPanelOpen, setDesktopPanelOpen] = useState(false);
  const [page, showPage] = useState<NavPage>(() =>
    typeof window === "undefined" ? "chat" : pageFromSearch(window.location.search));
  const setPage = (next: NavPage) => {
    const url = new URL(window.location.href);
    if (pageFromSearch(url.search) !== next) {
      if (next === "chat") url.searchParams.delete("page");
      else url.searchParams.set("page", next);
      window.history.pushState(null, "", url);
    }
    showPage(next);
  };
  useEffect(() => {
    const restore = () => { showPage(pageFromSearch(window.location.search)); setDrawer(null); };
    window.addEventListener("popstate", restore);
    return () => window.removeEventListener("popstate", restore);
  }, []);
  const [drawer, setDrawer] = useState<"sessions" | "changes" | null>(null);
  const panelOpen = compact ? drawer === "changes" : desktopPanelOpen;
  const setPanelOpen = (open: boolean) => {
    if (compact) {
      if (open && document.activeElement instanceof HTMLElement) drawerTrigger.current = document.activeElement;
      setDrawer(open ? "changes" : null);
    } else setDesktopPanelOpen(open);
  };
  const [speechEnabled, setSpeechEnabled] = useState(() => loadSpeechEnabled());
  const speechSupported = useMemo(() => isSpeechSupported(), []);
  useEffect(() => {
    if (!speechSupported || !speechEnabled) return;
    const onFirstGesture = () => {
      unlockSpeech(true);
      window.removeEventListener("pointerdown", onFirstGesture);
      window.removeEventListener("keydown", onFirstGesture);
    };
    window.addEventListener("pointerdown", onFirstGesture, { once: true });
    window.addEventListener("keydown", onFirstGesture, { once: true });
    return () => {
      window.removeEventListener("pointerdown", onFirstGesture);
      window.removeEventListener("keydown", onFirstGesture);
    };
  }, [speechSupported, speechEnabled]);
  const [providerModal, setProviderModal] = useState<"switch" | "create" | null>(null);
  const [newFolderDialog, setNewFolderDialog] = useState<{ withProvider: boolean; initialPath?: string } | null>(null);
  const [pendingNewFolder, setPendingNewFolder] = useState<string | null>(null);
  const [createProjectDialog, setCreateProjectDialog] = useState<{ initialDirectory?: string } | null>(null);
  const [editingProject, setEditingProject] = useState<ProjectRecord | null>(null);
  const [importProjectsOpen, setImportProjectsOpen] = useState(false);
  const [configuringProject, setConfiguringProject] = useState<ProjectRecord | null>(null);
  const [registeredProjects, setRegisteredProjects] = useState<ProjectRecord[]>([]);
  const [selectedProjectId, setSelectedProjectId] = useState<string | null>(() => {
    try { return window.sessionStorage.getItem("drift.selectedProjectId"); } catch { return null; }
  });
  const [projectsLoading, setProjectsLoading] = useState(false);
  const [projectsError, setProjectsError] = useState<string | null>(null);
  const selectProject = (id: string | null) => {
    setSelectedProjectId(id);
    try {
      if (id) window.sessionStorage.setItem("drift.selectedProjectId", id);
      else window.sessionStorage.removeItem("drift.selectedProjectId");
    } catch { /* ignore storage restrictions */ }
  };
  const refreshProjects = async () => {
    setProjectsLoading(true);
    setProjectsError(null);
    try {
      setRegisteredProjects(await controller.listProjects(true));
    } catch (err) {
      setProjectsError(err instanceof Error ? err.message : "Could not load projects.");
    } finally {
      setProjectsLoading(false);
    }
  };
  useEffect(() => {
    if (status.kind === "connected") void refreshProjects();
  }, [status.kind]);
  const beginNewSession = (initialPath?: string, withProvider = false) => {
    setPendingNewFolder(null);
    setNewFolderDialog({ withProvider, ...(initialPath ? { initialPath } : {}) });
    if (compact) setDrawer(null);
  };
  const [desktopSidebarOpen, setDesktopSidebarOpen] = useState(() => !loadSidebarCollapsed());
  useEffect(() => {
    if (status.kind === "login_required") {
      setNewFolderDialog(null);
      setPendingNewFolder(null);
      setCreateProjectDialog(null);
      setEditingProject(null);
      setRegisteredProjects([]);
      selectProject(null);
      setProjectsError(null);
      setProviderModal(null);
    }
  }, [status.kind]);
  const sidebarOpen = compact ? drawer === "sessions" : desktopSidebarOpen;
  // A collapsed desktop sidebar slides over the page while the mouse is on it.
  const [hoverSidebar, setHoverSidebar] = useState(false);
  // Wait before sliding out, so a quick click on a rail icon is not covered.
  const hoverTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const hoverRail = (over: boolean) => {
    clearTimeout(hoverTimer.current);
    if (over) hoverTimer.current = setTimeout(() => setHoverSidebar(true), 350);
  };
  const peek = !compact && !sidebarOpen && hoverSidebar;
  const setSidebarOpen = (open: boolean) => {
    hoverRail(false);
    setHoverSidebar(false);
    if (compact) {
      if (open && document.activeElement instanceof HTMLElement) drawerTrigger.current = document.activeElement;
      setDrawer(open ? "sessions" : null);
    } else {
      setDesktopSidebarOpen(open);
      saveSidebarCollapsed(!open);
    }
  };
  const drawerOpen = compact && drawer !== null && (drawer !== "changes" || !!session);
  const drawerTrigger = useRef<HTMLElement | null>(null);
  useEffect(() => {
    if (!compact) setDrawer(null);
  }, [compact]);
  useEffect(() => {
    if (!session && drawer === "changes") setDrawer(null);
  }, [!!session, drawer]);
  useEffect(() => {
    if (!drawerOpen || providerModal || approvals.length) return;
    const selector = drawer === "sessions" ? ".sidebar .sidebar-toggle" : ".changes .close";
    const frame = requestAnimationFrame(() => document.querySelector<HTMLElement>(selector)?.focus());
    const escape = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !event.defaultPrevented) {
        event.preventDefault();
        setDrawer(null);
      }
    };
    window.addEventListener("keydown", escape);
    return () => {
      cancelAnimationFrame(frame);
      window.removeEventListener("keydown", escape);
    };
  }, [drawerOpen, drawer, providerModal, approvals.length]);
  useEffect(() => {
    if (drawerOpen) return;
    const trigger = drawerTrigger.current;
    drawerTrigger.current = null;
    if (trigger && !providerModal && !approvals.length) {
      if (trigger.isConnected) trigger.focus();
      else if (compact) document.querySelector<HTMLElement>(".main .sidebar-toggle")?.focus();
    }
  }, [drawerOpen, providerModal, approvals.length, compact]);
  const [theme, setTheme] = useTheme();
  const attention = useAttention(approvals);
  const [sidebarWidth, setSidebarWidth] = useState(() => loadSidebarWidth());
  const [panelWidth, setPanelWidth] = useState(() => loadPanelWidth());
  const [sessionLayout, setSessionLayout] = useState<SessionLayout>(() => loadSessionLayout());
  const effectiveLayout: SessionLayout = compact ? "1x1" : sessionLayout;
  const { cols: gridCols, rows: gridRows } = layoutDims(effectiveLayout);
  const gridCap = layoutCapacity(effectiveLayout);
  const paneIds = useMemo(
    () => visibleSessionIds(app.openOrder, app.activeId, effectiveLayout),
    [app.openOrder, app.activeId, effectiveLayout],
  );
  const [diffFullscreen, setDiffFullscreen] = useState(false);
  const [exitDiffFullscreen, setExitDiffFullscreen] = useState(0);
  const inGrid = page === "chat" && gridCap > 1 && !diffFullscreen;
  const backToGrid = () => {
    setPage("chat");
    setExitDiffFullscreen((n) => n + 1);
    if (layoutCapacity(sessionLayout) === 1) {
      const next = loadGridLayout();
      setSessionLayout(next);
      saveSessionLayout(next);
    }
  };
  const layerRef = useRef<HTMLDivElement>(null);
  const sidebarWidthRef = useRef(sidebarWidth);
  const panelWidthRef = useRef(panelWidth);
  const draftsRef = useRef<Record<string, string>>({});
  sidebarWidthRef.current = sidebarWidth;
  panelWidthRef.current = panelWidth;

  useEffect(() => {
    const el = layerRef.current;
    if (!el) return;
    el.style.setProperty("--sidebar-w", `${sidebarWidth}px`);
    el.style.setProperty("--panel-w", `${panelWidth}px`);
  }, [sidebarWidth, panelWidth]);

  // A server that wants a sign-in replaces the whole page with the form: nothing
  // else is rendered, so there is nothing of a previous user's to show or click.
  if (status.kind === "login_required") {
    return <LoginView reason={status.reason} onSubmit={(u, p) => controller.signIn(u, p)} />;
  }

  return (
    <div className={`app${session && panelOpen && page === "chat" ? " with-panel" : ""}${!sidebarOpen ? " sidebar-collapsed" : ""}`}>
      {/* While a decision is pending, nothing behind it can be clicked or typed into. */}
      <div ref={layerRef} className="layer" inert={approvals.length > 0}>
      {drawerOpen && (
        <button type="button" className="drawer-backdrop" tabIndex={-1}
          aria-label="Close panel" onClick={() => setDrawer(null)} />
      )}
      {!compact && !sidebarOpen && (
        <SidebarRail
          page={page}
          pendingApprovals={approvals.length}
          onExpand={() => setSidebarOpen(true)}
          onNew={() => beginNewSession()}
          onNavigate={setPage}
          onHover={hoverRail}
        />
      )}
      {(sidebarOpen || peek) && (
      <div className={peek ? "sidebar-slot peek" : "sidebar-slot"}
        onPointerLeave={() => setHoverSidebar(false)}>
      <Sidebar
        peek={peek}
        sessions={app.sessions.filter(s => !s.delegate)}
        activeId={app.activeId}
        page={page}
        pendingApprovals={approvals.length}
        onNavigate={(next) => { setPage(next); if (compact) setDrawer(null); }}
        theme={theme}
        onThemeChange={setTheme}
        onSelect={(id) => { setPage("chat"); if (compact) setDrawer(null); void controller.select(id); }}
        onNew={() => beginNewSession()}
        onNewWithProvider={() => beginNewSession(undefined, true)}
        onDelete={(id) => { delete draftsRef.current[id]; void controller.remove(id); }}
        onSignOut={loginEnabled ? () => void controller.signOut() : undefined}
        onCollapse={() => setSidebarOpen(peek)}
        resizer={peek ? undefined :
          <ResizeHandle
            side="left"
            label={t.resizeSidebar}
            value={sidebarWidth}
            min={SIDEBAR_MIN}
            max={SIDEBAR_MAX}
            onStart={() => sidebarWidthRef.current}
            onMove={(start, dx) => setSidebarWidth(clampSidebarWidth(start + dx, window.innerWidth))}
            onEnd={() => saveSidebarWidth(sidebarWidthRef.current)}
            onStep={(d) => {
              const next = clampSidebarWidth(sidebarWidthRef.current + d, window.innerWidth);
              setSidebarWidth(next);
              saveSidebarWidth(next);
            }}
            onReset={() => {
              setSidebarWidth(SIDEBAR_DEFAULT);
              saveSidebarWidth(SIDEBAR_DEFAULT);
            }}
          />
        }
      />
      </div>
      )}
      <main className="main" inert={drawerOpen}>
        {(page !== "chat" || !session) && compact && !sidebarOpen && (
          <button
            type="button"
            className="sidebar-toggle empty-sidebar-toggle"
            aria-label={t.expandSidebar}
            aria-expanded={sidebarOpen}
            title={t.expandSidebar}
            onClick={() => setSidebarOpen(true)}
          >
            <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <rect x="3" y="3" width="18" height="18" rx="2" />
              <line x1="9" y1="3" x2="9" y2="21" />
              <polyline points="13 10 15 12 13 14" />
            </svg>
          </button>
        )}
        <Banner controller={controller} />
        {error && <div className="banner error" role="alert">{error}</div>}
        {page !== "chat" && (
          <WorkspacePage
            key={page}
            page={page}
            app={app}
            providers={providers}
            approvalsCount={approvals.length}
            theme={theme}
            onThemeChange={setTheme}
            speechEnabled={speechEnabled}
            speechSupported={speechSupported}
            onSpeechChange={(next) => { setSpeechEnabled(next); saveSpeechEnabled(next); controller.setSpeechEnabled(next); }}
            onNavigate={(next) => setPage(next)}
            onOpenSession={(id) => { setPage("chat"); void controller.select(id); }}
            onNewSession={(folder) => beginNewSession(folder)}
            registeredProjects={registeredProjects}
            onOpenCreateProject={(initialDirectory) => setCreateProjectDialog({ ...(initialDirectory ? { initialDirectory } : {}) })}
            onOpenEditProject={(project) => setEditingProject(project)}
            onOpenDiscoverProjects={() => setImportProjectsOpen(true)}
            onConfigureProject={(project) => setConfiguringProject(project)}
            onToggleArchiveProject={(project) => {
              void controller
                .updateProject(project.id, {
                  archived: !project.archived,
                  expectedRevision: project.revision,
                })
                .then((updated) => {
                  setRegisteredProjects((prev) =>
                    prev.map((p) => (p.id === updated.id ? updated : p)),
                  );
                })
                .catch((err) => {
                  setProjectsError(
                    err instanceof Error ? err.message : "Could not update project archive state.",
                  );
                });
            }}
            selectedProjectId={selectedProjectId}
            onSelectProject={selectProject}
            projectDetailLoading={projectsLoading}
            projectDetailError={projectsError}
            onRetryProjectDetail={() => void refreshProjects()}
            onDeleteSession={(id) => { delete draftsRef.current[id]; void controller.remove(id); }}
            onOpenProviderDialog={() => { if (app.activeId) setProviderModal("switch"); else beginNewSession(undefined, true); }}
            onSetMode={(id, mode) => void controller.setMode(id, mode)}
            getPlan={(id) => controller.getPlan(id)}
            getScheduler={(id) => controller.getScheduler(id)}
            onCreateSchedule={async (schedule) => {
              await controller.createWorkspaceSchedule({
                name: schedule.name,
                targetMode: schedule.targetMode,
                targetSessionId: schedule.targetMode === "session" ? schedule.sessionId : null,
                projectId: schedule.projectId ?? null,
                kind: schedule.kind,
                expression: schedule.expression,
                timezone: schedule.timezone,
                nextRunAt: schedule.nextRunAt,
                misfirePolicy: schedule.misfirePolicy,
              });
            }}
            onUpdateSchedule={async (schedule, status) => {
              const allowedStatus = status === "running" || status === "paused" || status === "cancelled" ? status : undefined;
              await controller.updateWorkspaceSchedule({
                id: schedule.id,
                name: schedule.name,
                expression: schedule.expression,
                timezone: schedule.timezone,
                status: allowedStatus,
                nextRunAt: schedule.nextRunAt,
                lastRunAt: schedule.lastRunAt,
                misfirePolicy: schedule.misfirePolicy,
              });
            }}
            onTriggerSchedule={async (schedule, occurrenceKey) => {
              await controller.triggerWorkspaceSchedule(schedule.id, occurrenceKey);
            }}
            onCreateDelegation={async (record) => {
              await controller.createWorkspaceDelegation({
                requestId: record.id,
                parentSessionId: record.parentSessionId,
                targetSessionId: record.targetSessionId || null,
                summary: record.prompt,
              });
            }}
            onTransitionDelegation={async (id, nextStatus, note) => {
              await controller.updateWorkspaceDelegationStatus({
                id,
                status: nextStatus,
                summary: note,
              });
            }}
            onRetryDelegation={async (prev, attempt) => {
              await controller.retryWorkspaceDelegation(prev.id, attempt.id);
            }}
            refreshSummary={async () => {
              await Promise.all([controller.refreshSessions(), controller.refreshProviders(app.activeId ?? undefined), refreshProjects()]);
            }}
            getHistory={ids => controller.delegationHistory(ids)}
            getInventory={(id) => controller.getWorkspaceInventory(id)}
          />
        )}
        {page === "chat" && !session && (
          <div className="empty-state">
            <span className="empty-icon" aria-hidden="true">🌊</span>
            <div className="empty-title">{t.appName}</div>
            <div className="empty-slogan">{t.appSlogan}</div>
            <div className="empty-hint">{t.selectOrCreate}</div>
          </div>
        )}
        {session && (
          <div className="workspace-chat-view" hidden={page !== "chat"}>
            <header className="top">
              {compact && !sidebarOpen && (
                <button
                  type="button"
                  className="sidebar-toggle"
                  aria-label={t.expandSidebar}
                  aria-expanded={sidebarOpen}
                  title={t.expandSidebar}
                  onClick={() => setSidebarOpen(true)}
                >
                  <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                    <rect x="3" y="3" width="18" height="18" rx="2" />
                    <line x1="9" y1="3" x2="9" y2="21" />
                    <polyline points="13 10 15 12 13 14" />
                  </svg>
                </button>
              )}
              <div className="stabs" role="tablist" aria-label={t.openSessions}>
                {app.openOrder.map((id) => {
                  const s = app.open[id];
                  if (!s) return null;
                  const active = id === app.activeId;
                  return (
                    <div key={id} className={`stab${active ? " on" : ""}`}>
                      <button
                        type="button"
                        role="tab"
                        aria-selected={active}
                        className="stab-btn"
                        title={s.title}
                        data-session-tab={id}
                        onClick={() => controller.select(id)}
                      >
                        {(s.busy || s.replaying) && <span className="stab-dot" aria-hidden="true" />}
                        <span className="stab-name">{s.title}</span>
                      </button>
                      <button
                        type="button"
                        className="stab-close"
                        aria-label={t.closeTab(s.title)}
                        title={t.closeTab(s.title)}
                        onClick={() => { delete draftsRef.current[id]; controller.closeTab(id); }}
                      >
                        ×
                      </button>
                    </div>
                  );
                })}
              </div>
              <div className="top-controls">
              {session.modes && (
                <label className="mode">
                  <span>{t.mode}</span>
                  <select name="app-session-modes-current"
                    aria-label={t.mode}
                    value={session.modes.current}
                    onChange={(e) => void controller.setMode(session.id, e.target.value)}
                    disabled={!connected}
                  >
                    {session.modes.available.map((m) => <option key={m.id} value={m.id} title={m.description}>{m.name}</option>)}
                  </select>
                </label>
              )}
              <button
                type="button"
                className="provider-btn"
                onClick={() => setProviderModal("switch")}
                disabled={!connected}
                title={t.providerTitle}
              >
                {(() => {
                  const sp = sessionProviders[session.id];
                  if (sp) return `${sp.label}${sp.model ? ` · ${sp.model}` : ""}`;
                  if (providers?.defaultModel) {
                    return `${providers.defaultProvider ? `${providers.defaultProvider} · ` : ""}${providers.defaultModel}`;
                  }
                  return t.provider;
                })()}
              </button>
              {session.usage && session.usage.size > 0 && (
                <span className="usage">{formatTokens(session.usage.used)} / {formatTokens(session.usage.size)} {t.tokens}</span>
              )}
              {speechSupported && (
                <button
                  type="button"
                  className={`voice-toggle${speechEnabled ? " on" : ""}`}
                  aria-pressed={speechEnabled}
                  aria-label={speechEnabled ? t.voiceOn : t.voiceOff}
                  title={speechEnabled ? t.voiceOn : t.voiceOff}
                  onClick={() => {
                    const next = !speechEnabled;
                    setSpeechEnabled(next);
                    saveSpeechEnabled(next);
                    controller.setSpeechEnabled(next);
                  }}
                >
                  {speechEnabled ? (
                    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                      <polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5" />
                      <path d="M15.54 8.46a5 5 0 0 1 0 7.07" />
                      <path d="M19.07 4.93a10 10 0 0 1 0 14.14" />
                    </svg>
                  ) : (
                    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                      <polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5" />
                      <line x1="22" y1="9" x2="16" y2="15" />
                      <line x1="16" y1="9" x2="22" y2="15" />
                    </svg>
                  )}
                </button>
              )}
              {!compact && (
                <LayoutPicker
                  value={sessionLayout}
                  onChange={(next) => {
                    setSessionLayout(next);
                    saveSessionLayout(next);
                  }}
                />
              )}
              <ChangesToggle session={session} open={panelOpen} onToggle={() => setPanelOpen(!panelOpen)} />
              <button
                type="button"
                className="sidebar-toggle"
                aria-label={panelOpen ? "Collapse right drawer" : "Expand right drawer"}
                aria-pressed={panelOpen}
                title={panelOpen ? "Collapse right drawer" : "Expand right drawer"}
                onClick={() => setPanelOpen(!panelOpen)}
              >
                <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                  <rect x="3" y="3" width="18" height="18" rx="2" />
                  <line x1="15" y1="3" x2="15" y2="21" />
                  {panelOpen ? (
                    <polyline points="10 10 12 12 10 14" />
                  ) : (
                    <polyline points="11 10 9 12 11 14" />
                  )}
                </svg>
              </button>
              </div>
            </header>
            {effectiveLayout === "1x1" ? (
              <>
                <Chat key={`chat-${session.id}`} session={session} connected={connected} onStop={() => controller.stop(session.id)} onPromote={(id) => void controller.promotePrompt(session.id, id)} onRemoveQueued={(id) => void controller.removeQueuedPrompt(session.id, id)} onLoadOlder={() => void controller.loadOlder(session.id)} onReadFile={(path) => controller.readFile(session.id, path)} />
                <Composer
                  key={`composer-${session.id}`}
                  disabled={!connected || session.replaying}
                  attachmentCapabilities={attachmentCapabilities}
                  pending={session.pending ?? 0}
                  busy={session.busy}
                  thinkingControl={session.thinkingLevel && (
                    <label className="composer-thinking">
                      <select name="app-thinking-level" aria-label="Thinking level" value={session.thinkingLevel.currentValue}
                        disabled={!connected || session.busy} onChange={e => void controller.setThinkingLevel(session.id, e.target.value)}>
                        {session.thinkingLevel.options.map(value => <option key={value} value={value}>{value === "default" ? "Default" : value === "none" ? "Off" : value === "on" ? "On" : value === "xhigh" ? "Extra high" : value[0]!.toUpperCase() + value.slice(1)}</option>)}
                      </select>
                    </label>
                  )}
                  commands={commands}
                  history={userHistory}
                  initialText={draftsRef.current[session.id] ?? ""}
                  onDraftChange={(text) => { draftsRef.current[session.id] = text; }}
                  onSend={(text, attachments) => void controller.send(session.id, text, false, attachments)}
                />
              </>
            ) : (
              <div
                className="session-grid"
                style={{
                  gridTemplateColumns: `repeat(${gridCols}, minmax(0, 1fr))`,
                  gridTemplateRows: `repeat(${gridRows}, minmax(0, 1fr))`,
                }}
              >
                {paneIds.map((id) => {
                  const s = app.open[id];
                  if (!s) return null;
                  return (
                    <SessionPane
                      key={`pane-${id}`}
                      session={s}
                      active={id === app.activeId}
                      connected={connected}
                      attachmentCapabilities={attachmentCapabilities}
                      initialText={draftsRef.current[id] ?? ""}
                      onDraftChange={(text) => { draftsRef.current[id] = text; }}
                      onFocus={() => { if (app.activeId !== id) void controller.select(id); }}
                      onClose={() => { delete draftsRef.current[id]; controller.closeTab(id); }}
                      onStop={() => controller.stop(id)}
                      onPromote={(rid) => void controller.promotePrompt(id, rid)}
                      onRemoveQueued={(rid) => void controller.removeQueuedPrompt(id, rid)}
                      onLoadOlder={() => void controller.loadOlder(id)}
                      onReadFile={(path) => controller.readFile(id, path)}
                      onThinkingChange={(level) => void controller.setThinkingLevel(id, level)}
                      onSend={(text, attachments) => void controller.send(id, text, false, attachments)}
                    />
                  );
                })}
                {Array.from({ length: Math.max(0, gridCap - paneIds.length) }).map((_, i) => (
                  <div key={`empty-${i}`} className="session-pane empty">
                    <span>{t.emptyPaneHint}</span>
                    <button type="button" onClick={() => beginNewSession()}>+ {t.newSession}</button>
                  </div>
                ))}
              </div>
            )}
          </div>
        )}
      </main>
      {!compact && session && !inGrid && (
        <button type="button" className="back-to-grid" title={t.backToGrid} onClick={backToGrid}>
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinejoin="round" aria-hidden="true">
            <path d="M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3zM14 14h7v7h-7z" />
          </svg>
          <span>{t.backToGrid}</span>
        </button>
      )}
      {page === "chat" && session && panelOpen && (
        <DiffPanel
          key={session.id}
          session={session}
          onLoadAllHistory={() => void controller.loadAllHistory(session.id)}
          exitFullscreenSignal={exitDiffFullscreen}
          onFullscreenChange={setDiffFullscreen}
          base={baseOf(session.id, app.sessions)}
          onClose={() => setPanelOpen(false)}
          onListDir={(path) => controller.listDir(session.id, path)}
          onReadFile={(path) => controller.readFile(session.id, path)}
          resizer={
            <ResizeHandle
              side="right"
              label={t.resizeChanges}
              value={panelWidth}
              min={PANEL_MIN}
              max={PANEL_MAX}
              onStart={() => panelWidthRef.current}
              onMove={(start, dx) => setPanelWidth(clampPanelWidth(start - dx, window.innerWidth, sidebarWidthRef.current))}
              onEnd={() => savePanelWidth(panelWidthRef.current)}
              onStep={(d) => {
                const next = clampPanelWidth(panelWidthRef.current + d, window.innerWidth, sidebarWidthRef.current);
                setPanelWidth(next);
                savePanelWidth(next);
              }}
              onReset={() => {
                setPanelWidth(PANEL_DEFAULT);
                savePanelWidth(PANEL_DEFAULT);
              }}
            />
          }
        />
      )}
      </div>
      <Notices notices={notices} controller={controller} />
      {attention.offer && (
        <div className="notify-offer" role="region" aria-label={t.notifyOffer}>
          <span>{t.notifyOffer}</span>
          <button type="button" onClick={attention.enable}>{t.notifyEnable}</button>
          <button type="button" onClick={attention.dismiss}>{t.notifyLater}</button>
        </div>
      )}
      {approvals[0] && (
        <ApprovalDialog
          request={approvals[0].request}
          waiting={approvals.length - 1}
          onAnswer={(req, outcome) => controller.answerApproval(req, outcome)}
        />
      )}
      {configuringProject && (
        <ProjectConfigDialog
          project={configuringProject}
          availableProviders={providers?.providers.map((p) => p.name)}
          onClose={() => setConfiguringProject(null)}
          onSubmit={async (id, patch) => {
            const updated = await controller.updateProject(id, patch);
            setRegisteredProjects((prev) => prev.map((p) => (p.id === updated.id ? updated : p)));
            return updated;
          }}
        />
      )}
      {importProjectsOpen && (
        <ProjectImportDialog
          onDiscover={() => controller.discoverProjects()}
          onImport={(dirs) => controller.importProjects(dirs)}
          onClose={() => setImportProjectsOpen(false)}
          onImported={() => void refreshProjects()}
        />
      )}
      {editingProject && (
        <ProjectEditDialog
          project={editingProject}
          onClose={() => setEditingProject(null)}
          onSubmit={async (id, patch) => {
            const updated = await controller.updateProject(id, patch);
            setRegisteredProjects((prev) => prev.map((p) => (p.id === updated.id ? updated : p)));
            return updated;
          }}
        />
      )}
      {createProjectDialog && (
        <ProjectCreateDialog
          sessions={app.sessions}
          allowServerWorkspace={loginEnabled === false}
          listProjectDirs={(sessionId, path) => controller.listProjectDirs(sessionId, path)}
          createProjectDir={(sessionId, path, name) => controller.createProjectDir(sessionId, path, name)}
          initialDirectory={createProjectDialog.initialDirectory}
          onClose={() => setCreateProjectDialog(null)}
          onSubmitProject={async (input) => {
            const created = await controller.createProject(input);
            setRegisteredProjects((prev) => [created, ...prev.filter((p) => p.id !== created.id)]);
            return created;
          }}
        />
      )}
      {newFolderDialog && (
        <ProjectFolderDialog
          sessions={app.sessions}
          allowServerWorkspace={loginEnabled === false}
          listProjectDirs={(sessionId, path) => controller.listProjectDirs(sessionId, path)}
          createProjectDir={(sessionId, path, name) => controller.createProjectDir(sessionId, path, name)}
          initialPath={newFolderDialog.initialPath}
          withProvider={newFolderDialog.withProvider}
          error={error}
          onClose={() => setNewFolderDialog(null)}
          onCreate={async (folder) => {
            if (newFolderDialog.withProvider) {
              setPendingNewFolder(folder);
              setNewFolderDialog(null);
              setProviderModal("create");
              return true;
            }
            const created = await controller.newSession(undefined, folder);
            if (created) {
              setNewFolderDialog(null);
              setPage("chat");
              return true;
            }
            return false;
          }}
        />
      )}
      {providerModal && (
        <ProviderDialog
          mode={providerModal}
          providers={providers}
          busy={providerModal === "switch" ? session?.busy : false}
          onClose={() => { setProviderModal(null); setPendingNewFolder(null); }}
          onSubmit={async (input) => {
            if (providerModal === "create") {
              if (!pendingNewFolder) return false;
              const id = await controller.newSession(input, pendingNewFolder);
              if (!id) return false;
              setPendingNewFolder(null);
              setPage("chat");
              return true;
            }
            if (session) return controller.setProvider(session.id, input);
            return false;
          }}
        />
      )}
    </div>
  );
}

/** The project directory a session belongs to, so file paths can be shown relative to it. */
function baseOf(id: string, sessions: readonly { id: string; cwd: string }[]): string {
  return sessions.find((s) => s.id === id)?.cwd ?? "";
}

function ChangesToggle({ session, open, onToggle }: { session: import("../store/model").SessionState; open: boolean; onToggle(): void }) {
  const ledger = useLedger(session);
  return (
    <button type="button" className="toggle" aria-pressed={open} onClick={onToggle}>
      {t.openPanel}{ledger.files.length > 0 ? ` (${ledger.files.length})` : ""}
    </button>
  );
}

function SessionPane({
  session,
  active,
  connected,
  attachmentCapabilities,
  initialText,
  onDraftChange,
  onFocus,
  onClose,
  onStop,
  onPromote,
  onRemoveQueued,
  onLoadOlder,
  onReadFile,
  onThinkingChange,
  onSend,
}: {
  session: import("../store/model").SessionState;
  active: boolean;
  connected: boolean;
  attachmentCapabilities?: import("../lib/attachments").AttachmentCapabilities;
  initialText: string;
  onDraftChange(text: string): void;
  onFocus(): void;
  onClose(): void;
  onStop(): void;
  onPromote(requestId: string): void;
  onRemoveQueued(requestId: string): void;
  onLoadOlder(): void;
  onReadFile(path: string): Promise<import("../acp/client").ReadFileResult>;
  onThinkingChange(level: string): void;
  onSend(text: string, attachments?: readonly import("../lib/attachments").Attachment[]): void;
}) {
  const commands = useMemo(() => session.commands ?? [], [session.commands]);
  const userHistory = useMemo(() => {
    const out: string[] = [];
    for (const it of session.items) {
      if (it.kind === "user" && it.text && out[out.length - 1] !== it.text) out.push(it.text);
    }
    return out;
  }, [session.items]);

  return (
    <section
      className={`session-pane${active ? " active" : ""}`}
      aria-label={session.title}
      onPointerDown={onFocus}
      onFocus={onFocus}
    >
      <div className="pane-head">
        {(session.busy || session.replaying) && <span className="stab-dot" aria-hidden="true" />}
        <span className="pane-title" title={session.title}>{session.title}</span>
        <button
          type="button"
          className="stab-close"
          aria-label={t.closeTab(session.title)}
          title={t.closeTab(session.title)}
          onClick={(e) => { e.stopPropagation(); onClose(); }}
        >
          ×
        </button>
      </div>
      <Chat
        session={session}
        connected={connected}
        onStop={onStop}
        onPromote={onPromote}
        onRemoveQueued={onRemoveQueued}
        onLoadOlder={onLoadOlder}
        onReadFile={onReadFile}
      />
      <Composer
        disabled={!connected || session.replaying}
        attachmentCapabilities={attachmentCapabilities}
        pending={session.pending ?? 0}
        busy={session.busy}
        thinkingControl={session.thinkingLevel && (
          <label className="composer-thinking">
            <select name="app-thinking-level-2"
              aria-label="Thinking level"
              value={session.thinkingLevel.currentValue}
              disabled={!connected || session.busy}
              onChange={(e) => onThinkingChange(e.target.value)}
            >
              {session.thinkingLevel.options.map((value) => (
                <option key={value} value={value}>
                  {value === "default" ? "Default" : value === "none" ? "Off" : value === "on" ? "On" : value === "xhigh" ? "Extra high" : value[0]!.toUpperCase() + value.slice(1)}
                </option>
              ))}
            </select>
          </label>
        )}
        commands={commands}
        history={userHistory}
        initialText={initialText}
        onDraftChange={onDraftChange}
        onSend={onSend}
      />
    </section>
  );
}

function LayoutPicker({
  value,
  onChange,
}: {
  value: SessionLayout;
  onChange(next: SessionLayout): void;
}) {
  const [open, setOpen] = useState(false);
  const [hover, setHover] = useState<{ rows: number; cols: number } | null>(null);
  const wrapRef = useRef<HTMLDivElement>(null);
  const current = layoutDims(value);
  const preview = hover ?? current;

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: PointerEvent) => {
      if (wrapRef.current && !wrapRef.current.contains(e.target as Node)) setOpen(false);
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(false);
    };
    window.addEventListener("pointerdown", onPointerDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("pointerdown", onPointerDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [open]);

  const rows = Array.from({ length: MAX_LAYOUT_ROWS }, (_, i) => i + 1);
  const cols = Array.from({ length: MAX_LAYOUT_COLS }, (_, i) => i + 1);

  return (
    <div className="layout-picker-wrap" ref={wrapRef}>
      <button
        type="button"
        className={`layout-trigger${open ? " open" : ""}`}
        aria-haspopup="menu"
        aria-expanded={open}
        aria-label={`${t.sessionLayout}: ${current.rows}×${current.cols}`}
        title={t.sessionLayout}
        onClick={() => {
          setHover(null);
          setOpen((v) => !v);
        }}
      >
        <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
          <rect x="3" y="3" width="7" height="7" />
          <rect x="14" y="3" width="7" height="7" />
          <rect x="14" y="14" width="7" height="7" />
          <rect x="3" y="14" width="7" height="7" />
        </svg>
        <span>{current.rows}×{current.cols}</span>
      </button>
      {open && (
        <div
          className="layout-popover"
          role="menu"
          aria-label={t.sessionLayout}
          onPointerLeave={() => setHover(null)}
        >
          <div className="layout-grid-cells">
            {rows.flatMap((r) =>
              cols.map((c) => {
                const inRange = r <= preview.rows && c <= preview.cols;
                const isCurrent = r <= current.rows && c <= current.cols;
                return (
                  <button
                    key={`${r}x${c}`}
                    type="button"
                    role="menuitem"
                    aria-label={`${r}×${c}`}
                    className={`layout-cell${inRange ? " in-range" : ""}${!hover && isCurrent ? " current" : ""}`}
                    onPointerEnter={() => setHover({ rows: r, cols: c })}
                    onFocus={() => setHover({ rows: r, cols: c })}
                    onClick={() => {
                      onChange(makeSessionLayout(r, c));
                      setOpen(false);
                      setHover(null);
                    }}
                  />
                );
              }),
            )}
          </div>
          <div className="layout-grid-label">{preview.rows} × {preview.cols}</div>
        </div>
      )}
    </div>
  );
}
