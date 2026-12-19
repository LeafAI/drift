import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import type { ListDirResult, PlanItem, ScheduledTimer, ReadFileResult, WorkspaceEntry } from "../acp/client";
import { RpcError } from "../acp/rpc";
import { buildLedger, cumulativeDiff, displayPath, editDiff, splitPath, type FileEntry } from "../diff/ledger";
import type { DiffResult, Fold, Line, Row } from "../diff/engine";
import { highlightLine, languageFor } from "../diff/highlight";
import { formatBytes, unavailableMessage } from "../diff/format";
import { buildChangedIndex, closeFileTab, normalizeRelPath, openFileTab, type ActivePanelTab, type ChangedIndex } from "../diff/panel-tabs";
import { groupDelegationsBySession } from "../diff/session-tables";
import { isRasterImageKind, previewKindFor } from "../diff/preview";
import type { SessionState } from "../store/model";
import { t } from "../strings";
import { FilePreview } from "./FilePreview";

export function formatSchedulerRemaining(timestamp: string, now: number): string {
  const seconds = Math.max(0, Math.ceil((Date.parse(timestamp) - now) / 1000));
  if (!Number.isFinite(seconds)) return "time unavailable";
  if (seconds === 0) return "due now";
  if (seconds < 60) return `in ${seconds}s`;
  if (seconds < 3600) return `in ${Math.ceil(seconds / 60)}m`;
  if (seconds < 86400) return `in ${Math.ceil(seconds / 3600)}h`;
  return `in ${Math.ceil(seconds / 86400)}d`;
}

export function formatSchedulerInterval(seconds: number): string {
  if (seconds < 60) return `${Math.round(seconds)}s`;
  if (seconds < 3600) return `${Math.round(seconds / 60)}m`;
  if (seconds < 86400) return `${Math.round(seconds / 3600)}h`;
  return `${Math.round(seconds / 86400)}d`;
}

function formatRpcError(e: unknown): string {
  if (e instanceof RpcError && typeof e.data === "string" && e.data.length > 0) {
    return `${e.message}: ${e.data}`;
  }
  return e instanceof Error ? e.message : String(e);
}

/** The tool-call ids in transcript order, which is the order edits happened in. */
function toolOrder(session: SessionState): string[] {
  return session.items.flatMap((i) => (i.kind === "tool" ? [i.id] : []));
}

export function useLedger(session: SessionState) {
  return useMemo(() => buildLedger(toolOrder(session), session.tools), [session.items, session.tools]);
}

function Code({ text, language }: { text: string; language: string | null }) {
  // Tokens are rendered as text inside spans: no HTML is ever built from file content.
  return (
    <>
      {highlightLine(text, language).map((tok, i) =>
        tok.cls ? <span key={i} className={`tk-${tok.cls}`}>{tok.text}</span> : tok.text,
      )}
    </>
  );
}

function DiffLine({ line, language }: { line: Line; language: string | null }) {
  const mark = line.kind === "add" ? "+" : line.kind === "del" ? "−" : " ";
  return (
    <tr className={`dl ${line.kind}`}>
      <td className="no old">{line.oldNo ?? ""}</td>
      <td className="no new">{line.newNo ?? ""}</td>
      <td className="mark" aria-hidden="true">{mark}</td>
      <td className="code">
        <Code text={line.text} language={language} />
        {line.crlf && <span className="eol" title={t.crlf}>␍</span>}
        {line.noEol && <span className="eol note" title={t.noEol}>⏎̸</span>}
      </td>
    </tr>
  );
}

function FoldRow({ fold, language }: { fold: Fold; language: string | null }) {
  const [open, setOpen] = useState(false);
  if (open) {
    return (
      <>
        {fold.hidden.map((l, i) => <DiffLine key={i} line={l} language={language} />)}
        <tr className="fold open">
          <td colSpan={4}><button type="button" onClick={() => setOpen(false)}>{t.collapse} {t.unmodifiedLines(fold.hidden.length)}</button></td>
        </tr>
      </>
    );
  }
  return (
    <tr className="fold">
      <td colSpan={4}>
        <button type="button" onClick={() => setOpen(true)}>⋯ {t.unmodifiedLines(fold.hidden.length)} · {t.expand}</button>
      </td>
    </tr>
  );
}

function Rows({ rows, language }: { rows: readonly Row[]; language: string | null }) {
  return (
    <table className="diff" aria-label="Diff">
      <tbody>
        {rows.map((r, i) => (r.kind === "fold" ? <FoldRow key={i} fold={r} language={language} /> : <DiffLine key={i} line={r} language={language} />))}
      </tbody>
    </table>
  );
}

function Result({ result, language }: { result: DiffResult; language: string | null }) {
  if (result.status === "unavailable") {
    return <div className="note">{unavailableMessage(result.reason, result.oldLines, result.newLines)}</div>;
  }
  if (result.identical) return <div className="note">{t.identicalAfterEdits}</div>;
  return <Rows rows={result.rows} language={language} />;
}

function Counts({ added, removed }: { added: number; removed: number }) {
  return (
    <span className="counts">
      <span className="plus">+{added}</span> <span className="minus">−{removed}</span>
    </span>
  );
}

function SourceLines({ path, file, loading, error }: { path: string; file?: ReadFileResult; loading: boolean; error?: string }) {
  const language = languageFor(path);
  if (loading && !file) return <div className="hint">{t.loadingFiles}</div>;
  if (error) return <div className="warn" role="alert">{error}</div>;
  if (!file) return null;
  if (file.binary || file.content === null) return <div className="note">{t.fileBinary}</div>;
  const lines = file.content.split(/\r?\n/);
  return (
    <>
      {file.truncated && <div className="note">{t.fileTruncated}</div>}
      <table className="diff source-table" aria-label={path}>
        <tbody>
          {lines.map((line, idx) => (
            <tr key={idx} className="dl ctx">
              <td className="no new">{idx + 1}</td>
              <td className="code"><Code text={line} language={language} /></td>
            </tr>
          ))}
        </tbody>
      </table>
    </>
  );
}

function FileView({
  entry,
  base,
  modeToggle,
  sourceView,
}: {
  entry: FileEntry;
  base: string;
  modeToggle?: ReactNode;
  sourceView?: ReactNode;
}) {
  // -1 means "all edits combined"; otherwise the index of one edit.
  const [which, setWhich] = useState(-1);
  const language = languageFor(entry.path);
  const combined = useMemo(() => cumulativeDiff(entry), [entry]);
  const picked = which >= 0 ? entry.edits[which] : undefined;
  const single = useMemo(() => (picked ? editDiff(picked) : null), [picked]);
  const { dir, name } = splitPath(displayPath(entry.path, base));

  return (
    <section className="file" data-path={entry.path}>
      <header>
        <span className="fname">{name}</span>
        <span className="fdir">{dir}</span>
        {entry.created && <span className="badge">{t.newFile}</span>}
        <Counts added={combined.added} removed={combined.removed} />
        {modeToggle}
      </header>

      {sourceView ?? (
        <>
          {entry.gaps.length > 0 && <div className="warn" role="note">{t.chainBroken}</div>}

          {entry.edits.length > 1 && (
            <div className="edits" role="tablist" aria-label={t.edits(entry.edits.length)}>
              <button type="button" role="tab" aria-selected={which === -1} className={which === -1 ? "on" : undefined} onClick={() => setWhich(-1)}>
                {t.allEdits}
              </button>
              {entry.edits.map((e, i) => (
                <button key={e.seq} type="button" role="tab" aria-selected={which === i} className={which === i ? "on" : undefined} onClick={() => setWhich(i)}>
                  {t.editN(i + 1)}
                </button>
              ))}
            </div>
          )}

          {entry.withheld.map((w) => (
            <div key={w.seq} className="note">
              {t.tooLargeToDiff(w.oldBytes === null ? "—" : formatBytes(w.oldBytes), formatBytes(w.newBytes))}
            </div>
          ))}

          {entry.edits.length > 0 && <Result result={single ?? combined.cumulative!} language={language} />}
        </>
      )}
    </section>
  );
}

interface DirCacheState {
  readonly entries: readonly WorkspaceEntry[];
  readonly loading: boolean;
  readonly error?: string;
  readonly truncated: boolean;
}

interface FileCacheState {
  readonly data?: ReadFileResult;
  readonly loading: boolean;
  readonly error?: string;
}

function FolderNodes({
  dirPath,
  dirs,
  expanded,
  changedIndex,
  activeFilePath,
  onToggleDir,
  onOpenFile,
}: {
  dirPath: string;
  dirs: Readonly<Record<string, DirCacheState>>;
  expanded: Readonly<Record<string, boolean>>;
  changedIndex: ChangedIndex;
  activeFilePath: string | null;
  onToggleDir(path: string): void;
  onOpenFile(path: string): void;
}) {
  const state = dirs[dirPath];
  if (!state) return null;
  if (state.loading && state.entries.length === 0) {
    return <div className="ftree-status">{t.loadingFiles}</div>;
  }
  if (state.error) {
    return <div className="ftree-status warn">{state.error}</div>;
  }
  if (state.entries.length === 0) {
    return <div className="ftree-status">{t.emptyFolder}</div>;
  }

  return (
    <ul className="ftree-group" role={dirPath === "" ? "tree" : "group"}>
      {state.entries.map((entry) => {
        if (entry.isDir) {
          const isOpen = !!expanded[entry.path];
          const hasChanges = changedIndex.changedDirs.has(entry.path);
          return (
            <li key={entry.path} role="treeitem" aria-expanded={isOpen}>
              <button
                type="button"
                className={`ftree-row is-dir${hasChanges ? " has-changes" : ""}`}
                onClick={() => onToggleDir(entry.path)}
                title={entry.path}
              >
                <span className="ftree-chev" aria-hidden="true">{isOpen ? "▾" : "▸"}</span>
                <span className="ftree-name">{entry.name}</span>
                {hasChanges && <span className="ftree-dot" aria-hidden="true" />}
              </button>
              {isOpen && (
                <FolderNodes
                  dirPath={entry.path}
                  dirs={dirs}
                  expanded={expanded}
                  changedIndex={changedIndex}
                  activeFilePath={activeFilePath}
                  onToggleDir={onToggleDir}
                  onOpenFile={onOpenFile}
                />
              )}
            </li>
          );
        }

        const changed = changedIndex.byPath.get(entry.path);
        const diff = changed ? cumulativeDiff(changed) : null;
        const isSelected = activeFilePath === entry.path;
        return (
          <li key={entry.path} role="treeitem">
            <button
              type="button"
              className={`ftree-row is-file${changed ? " changed" : ""}${isSelected ? " active" : ""}`}
              onClick={() => onOpenFile(entry.path)}
              title={entry.path}
              data-workspace-file={entry.path}
            >
              <span className="ftree-chev" aria-hidden="true" />
              <span className="ftree-name">{entry.name}</span>
              {changed && (
                <span className={`fbadge ${changed.created ? "added" : "modified"}`}>
                  {changed.created ? t.addedBadge : t.modifiedBadge}
                </span>
              )}
              {diff && <Counts added={diff.added} removed={diff.removed} />}
            </button>
          </li>
        );
      })}
      {state.truncated && <li className="ftree-status">{t.filesTruncated}</li>}
    </ul>
  );
}

export function DiffPanel({
  session,
  sessions,
  base,
  onClose,
  onListDir,
  onReadFile,
  onGetPlan,
  onGetScheduler,
  resizer,
}: {
  session: SessionState;
  sessions?: readonly SessionState[];
  base: string;
  onClose(): void;
  onListDir?: (path?: string) => Promise<ListDirResult>;
  onReadFile?: (path: string) => Promise<ReadFileResult>;
  onGetPlan?: (sessionId: string) => Promise<PlanItem[]>;
  onGetScheduler?: (sessionId: string) => Promise<ScheduledTimer[]>;
  resizer?: ReactNode;
}) {
  const allSessions = useMemo(() => (sessions && sessions.length > 0 ? sessions : [session]), [sessions, session]);
  const [plansBySession, setPlansBySession] = useState<Record<string, PlanItem[]>>({});
  const [planLoading, setPlanLoading] = useState(false);
  const [planFilter, setPlanFilter] = useState<"open" | "in_progress" | "closed" | "all">("open");
  const planVersion = allSessions
    .map((s) => {
      let planTools = 0;
      for (const tool of Object.values(s.tools)) {
        if (tool.title.toLowerCase().includes("plan")) planTools += 1;
      }
      return `${s.id}:${s.busy ? 1 : 0}:${planTools}`;
    })
    .join("|");
  const onGetPlanRef = useRef(onGetPlan);
  onGetPlanRef.current = onGetPlan;
  const hasGetPlan = Boolean(onGetPlan);
  useEffect(() => {
    const fetchPlan = onGetPlanRef.current;
    if (!hasGetPlan || !fetchPlan) return;
    let cancelled = false;
    setPlanLoading(true);
    void Promise.all(
      allSessions.map(async (s) => {
        try {
          const items = await fetchPlan(s.id);
          return [s.id, items] as const;
        } catch {
          return [s.id, [] as PlanItem[]] as const;
        }
      }),
    ).then((entries) => {
      if (cancelled) return;
      const next: Record<string, PlanItem[]> = {};
      for (const [id, items] of entries) next[id] = items;
      setPlansBySession(next);
      setPlanLoading(false);
    });
    return () => {
      cancelled = true;
    };
  }, [hasGetPlan, planVersion]);
  const planCounts = useMemo(() => {
    let open = 0;
    let inProgress = 0;
    let closed = 0;
    let all = 0;
    for (const s of allSessions) {
      for (const item of plansBySession[s.id] ?? []) {
        all += 1;
        if (item.status === "closed") closed += 1;
        else if (item.status === "in_progress") {
          inProgress += 1;
          open += 1;
        } else {
          open += 1;
        }
      }
    }
    return { open, in_progress: inProgress, closed, all };
  }, [allSessions, plansBySession]);
  const planGroups = useMemo(
    () =>
      allSessions
        .map((s) => ({
          sessionId: s.id,
          sessionTitle: s.title || s.id,
          items: (plansBySession[s.id] ?? []).filter((item) => {
            if (planFilter === "all") return true;
            if (planFilter === "closed") return item.status === "closed";
            if (planFilter === "in_progress") return item.status === "in_progress";
            return item.status !== "closed";
          }),
        }))
        .filter((g) => g.items.length > 0),
    [allSessions, plansBySession, planFilter],
  );
  const delegationGroups = useMemo(() => groupDelegationsBySession(allSessions), [allSessions]);
  const planCount = planCounts.open;
  const delegationCount = useMemo(() => delegationGroups.reduce((n, g) => n + g.delegations.length, 0), [delegationGroups]);
  const ledger = useLedger(session);
  const [activeTab, setActiveTab] = useState<ActivePanelTab>({ kind: "changes" });
  const [timersBySession, setTimersBySession] = useState<Record<string, ScheduledTimer[]>>({});
  const [timerLoading, setTimerLoading] = useState(false);
  const [timerError, setTimerError] = useState<string | null>(null);
  const [timerNow, setTimerNow] = useState(Date.now());
  const schedulerRef = useRef(onGetScheduler);
  schedulerRef.current = onGetScheduler;
  const schedulerSessions = allSessions.map((s) => s.id).join("|");
  const refreshScheduler = useCallback(() => {
    const fetch = schedulerRef.current;
    if (!fetch) return;
    setTimerLoading(true);
    void Promise.all(allSessions.map(async (s) => [s.id, await fetch(s.id)] as const))
      .then((results) => {
        setTimersBySession(Object.fromEntries(results));
        setTimerError(null);
      })
      .catch((error: unknown) => setTimerError(formatRpcError(error)))
      .finally(() => setTimerLoading(false));
  }, [schedulerSessions]);
  useEffect(() => {
    if (activeTab.kind !== "scheduler") return;
    let current = true;
    const run = () => {
      if (!current || document.visibilityState === "hidden") return;
      setTimerNow(Date.now());
      refreshScheduler();
    };
    run();
    const interval = setInterval(run, 10000);
    document.addEventListener("visibilitychange", run);
    return () => { current = false; clearInterval(interval); document.removeEventListener("visibilitychange", run); };
  }, [activeTab.kind, refreshScheduler]);
  const timerGroups = allSessions.map((s) => ({
    sessionId: s.id,
    sessionTitle: s.title || s.id,
    timers: timersBySession[s.id] ?? [],
  })).filter((group) => group.timers.length > 0);
  const timerCount = timerGroups.reduce((n, group) => n + group.timers.length, 0);
  const [openTabs, setOpenTabs] = useState<string[]>([]);
  const [workspaceRoot, setWorkspaceRoot] = useState<string>(base);
  const [dirs, setDirs] = useState<Record<string, DirCacheState>>({});
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const [fileCache, setFileCache] = useState<Record<string, FileCacheState>>({});
  const [fileViewMode, setFileViewMode] = useState<Record<string, "diff" | "preview" | "source">>({});
  const [fullscreen, setFullscreen] = useState(false);

  // Reset per-session tabs and directory/file caches when switching sessions.
  useEffect(() => {
    setActiveTab({ kind: "changes" });
    setOpenTabs([]);
    setWorkspaceRoot(base);
    setDirs({});
    setExpanded({});
    setFileCache({});
    setFileViewMode({});
    setFullscreen(false);
  }, [session.id, base]);

  useEffect(() => {
    if (!fullscreen) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setFullscreen(false);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [fullscreen]);

  const effectiveBase = workspaceRoot || base;
  const changedIndex = useMemo(() => buildChangedIndex(ledger.files, effectiveBase), [ledger.files, effectiveBase]);

  const totals = useMemo(
    () =>
      ledger.files.reduce(
        (acc, f) => {
          const d = cumulativeDiff(f);
          return { added: acc.added + d.added, removed: acc.removed + d.removed };
        },
        { added: 0, removed: 0 },
      ),
    [ledger],
  );

  const loadDir = useCallback(
    async (dirPath = "") => {
      if (!onListDir) return;
      setDirs((prev) => ({
        ...prev,
        [dirPath]: {
          entries: prev[dirPath]?.entries ?? [],
          loading: true,
          truncated: prev[dirPath]?.truncated ?? false,
        },
      }));
      try {
        const res = await onListDir(dirPath);
        if (res.root) setWorkspaceRoot(res.root);
        setDirs((prev) => ({
          ...prev,
          [dirPath]: { entries: res.entries, loading: false, truncated: res.truncated },
        }));
      } catch (e) {
        setDirs((prev) => ({
          ...prev,
          [dirPath]: {
            entries: prev[dirPath]?.entries ?? [],
            loading: false,
            error: formatRpcError(e),
            truncated: false,
          },
        }));
      }
    },
    [onListDir],
  );

  const loadFile = useCallback(
    async (relPath: string) => {
      if (!onReadFile) return;
      setFileCache((prev) => ({
        ...prev,
        [relPath]: { data: prev[relPath]?.data, loading: true },
      }));
      try {
        const data = await onReadFile(relPath);
        setFileCache((prev) => ({ ...prev, [relPath]: { data, loading: false } }));
      } catch (e) {
        setFileCache((prev) => ({
          ...prev,
          [relPath]: { loading: false, error: formatRpcError(e) },
        }));
      }
    },
    [onReadFile],
  );

  // Load the root directory when opening the Files tab for the first time.
  useEffect(() => {
    if (activeTab.kind === "files" && !dirs[""]) {
      void loadDir("");
    }
  }, [activeTab.kind, dirs, loadDir]);

  // Load file content when viewing an unchanged file or switching a changed file to Source/Preview view.
  useEffect(() => {
    if (activeTab.kind !== "file") return;
    const path = activeTab.path;
    const hasDiff = changedIndex.byPath.has(path);
    const kind = previewKindFor(path);
    const defaultMode = hasDiff ? "diff" : kind ? "preview" : "source";
    const mode = fileViewMode[path] ?? defaultMode;
    if ((mode === "source" || mode === "preview") && !fileCache[path] && onReadFile) {
      void loadFile(path);
    }
  }, [activeTab, changedIndex, fileViewMode, fileCache, loadFile, onReadFile]);

  const openTab = useCallback((path: string) => {
    setOpenTabs((prev) => openFileTab(prev, path));
    setActiveTab({ kind: "file", path });
  }, []);

  const closeTab = useCallback(
    (path: string) => {
      setOpenTabs((prev) => {
        const res = closeFileTab(prev, activeTab, path);
        setActiveTab(res.activeTab);
        return res.openTabs;
      });
    },
    [activeTab],
  );

  const toggleDir = useCallback(
    (dirPath: string) => {
      setExpanded((prev) => {
        const nextOpen = !prev[dirPath];
        if (nextOpen && !dirs[dirPath]) {
          void loadDir(dirPath);
        }
        return { ...prev, [dirPath]: nextOpen };
      });
    },
    [dirs, loadDir],
  );

  const refreshTree = useCallback(() => {
    void loadDir("");
    for (const [dirPath, isOpen] of Object.entries(expanded)) {
      if (isOpen && dirPath !== "") {
        void loadDir(dirPath);
      }
    }
  }, [expanded, loadDir]);

  const activeFilePath = activeTab.kind === "file" ? activeTab.path : null;

  return (
    <aside className={fullscreen ? "changes fullscreen" : "changes"} aria-label={t.changes}>
      {!fullscreen && resizer}
      <header className="ctop">
        <div className="ptabs" role="tablist" aria-label={t.changes}>
          <button
            type="button"
            role="tab"
            className={`ptab-fixed${activeTab.kind === "files" ? " on" : ""}`}
            aria-selected={activeTab.kind === "files"}
            onClick={() => setActiveTab({ kind: "files" })}
          >
            <span>{t.filesTab}</span>
          </button>
          <button
            type="button"
            role="tab"
            className={`ptab-fixed${activeTab.kind === "changes" ? " on" : ""}`}
            aria-selected={activeTab.kind === "changes"}
            onClick={() => setActiveTab({ kind: "changes" })}
          >
            <span>{t.changes}</span>
            {ledger.files.length > 0 && <span className="ptab-count">{ledger.files.length}</span>}
          </button>
          <button
            type="button"
            role="tab"
            className={`ptab-fixed${activeTab.kind === "plan" ? " on" : ""}`}
            aria-selected={activeTab.kind === "plan"}
            onClick={() => setActiveTab({ kind: "plan" })}
          >
            <span>{t.planTab}</span>
            {planCount > 0 && <span className="ptab-count">{planCount}</span>}
          </button>
          <button
            type="button"
            role="tab"
            className={`ptab-fixed${activeTab.kind === "delegations" ? " on" : ""}`}
            aria-selected={activeTab.kind === "delegations"}
            onClick={() => setActiveTab({ kind: "delegations" })}
          >
            <span>{t.delegationsTab}</span>
            {delegationCount > 0 && <span className="ptab-count">{delegationCount}</span>}
          </button>
          <button
            type="button"
            role="tab"
            className={`ptab-fixed${activeTab.kind === "scheduler" ? " on" : ""}`}
            aria-selected={activeTab.kind === "scheduler"}
            onClick={() => setActiveTab({ kind: "scheduler" })}
          >
            <span>{t.schedulerTab}</span>
            {timerCount > 0 && <span className="ptab-count">{timerCount}</span>}
          </button>
          {openTabs.map((path) => {
            const { name } = splitPath(path);
            const isActive = activeTab.kind === "file" && activeTab.path === path;
            const isChanged = changedIndex.byPath.has(path);
            return (
              <div key={path} className={`ptab${isActive ? " on" : ""}${isChanged ? " changed" : ""}`}>
                <button
                  type="button"
                  role="tab"
                  className="ptab-btn"
                  aria-selected={isActive}
                  title={path}
                  onClick={() => setActiveTab({ kind: "file", path })}
                >
                  {isChanged && <span className="ptab-dot" aria-hidden="true" />}
                  <span className="ptab-name">{name}</span>
                </button>
                <button
                  type="button"
                  className="ptab-close"
                  aria-label={t.closeTab(name)}
                  onClick={() => closeTab(path)}
                >
                  ×
                </button>
              </div>
            );
          })}
        </div>
        <button
          type="button"
          className="panel-expand"
          aria-label={fullscreen ? t.exitFullscreen : t.enterFullscreen}
          aria-pressed={fullscreen}
          title={fullscreen ? t.exitFullscreen : t.enterFullscreen}
          onClick={() => setFullscreen((f) => !f)}
        >
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            {fullscreen ? (
              <path d="M4 14h6v6M20 10h-6V4M14 10l7-7M10 14l-7 7" />
            ) : (
              <path d="M15 3h6v6M9 21H3v-6M21 3l-7 7M3 21l7-7" />
            )}
          </svg>
        </button>
        <button type="button" className="close" aria-label={t.closePanel} onClick={onClose}>×</button>
      </header>

      {activeTab.kind === "changes" && (
        <>
          {ledger.files.length === 0 && <div className="hint">{t.noChanges}</div>}
          {ledger.files.length > 0 && (
            <div className="cbody">
              <div className="csum">
                <span className="muted">{t.filesChanged(ledger.files.length)}</span>
                <Counts added={totals.added} removed={totals.removed} />
              </div>
              <ul className="tree" aria-label="Changed files">
                {ledger.files.map((f) => {
                  const d = cumulativeDiff(f);
                  const rel = normalizeRelPath(f.path, effectiveBase);
                  const { name } = splitPath(rel);
                  return (
                    <li key={f.path}>
                      <button type="button" title={rel} onClick={() => openTab(rel)} data-file={f.path}>
                        <span className="n">{name}</span>
                        <Counts added={d.added} removed={d.removed} />
                      </button>
                    </li>
                  );
                })}
              </ul>
              <div className="files">
                {ledger.files.map((f) => <FileView key={f.path} entry={f} base={effectiveBase} />)}
              </div>
            </div>
          )}
        </>
      )}

      {activeTab.kind === "plan" && (
        <div className="cbody">
          <div className="edits" role="group" aria-label="Filter plan items">
            {(
              [
                ["open", "Open"],
                ["in_progress", "In progress"],
                ["closed", "Closed"],
                ["all", "All"],
              ] as const
            ).map(([key, label]) => (
              <button
                key={key}
                type="button"
                className={planFilter === key ? "on" : undefined}
                aria-pressed={planFilter === key}
                onClick={() => setPlanFilter(key)}
              >
                {label} ({planCounts[key]})
              </button>
            ))}
          </div>
          <div className="files">
            {planGroups.length === 0 ? (
              <div className="hint">
                {planLoading
                  ? t.loadingHistory
                  : planCounts.all > 0
                    ? `No ${planFilter.replace("_", " ")} plan items.`
                    : t.noPlanItems}
              </div>
            ) : (
              planGroups.map((group) => (
                <section key={group.sessionId} className="file" data-session={group.sessionId}>
                  <header>
                    <span className="fname">{group.sessionTitle}</span>
                    <span className="fdir">{group.sessionId}</span>
                  </header>
                  <table className="diff plan-table" aria-label={`Plan items for ${group.sessionTitle}`}>
                    <thead>
                      <tr>
                        <th>Item</th>
                        <th>Status</th>
                      </tr>
                    </thead>
                    <tbody>
                      {group.items.map((item) => {
                        const mark = item.status === "closed" ? "[x]" : item.status === "in_progress" ? "[~]" : "[ ]";
                        return (
                          <tr key={item.id}>
                            <td title={item.content}>{mark} {item.content}</td>
                            <td>{item.status}</td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                </section>
              ))
            )}
          </div>
        </div>
      )}

      {activeTab.kind === "scheduler" && (
        <div className="cbody">
          <div className="ftoolbar">
            <span className="froot">{timerCount} scheduled {timerCount === 1 ? "timer" : "timers"}</span>
            <button type="button" className="frefresh" aria-label={t.schedulerRefresh}
              onClick={() => { setTimerNow(Date.now()); refreshScheduler(); }}>↻</button>
          </div>
          <div className="files scheduler-list" aria-label="Scheduled timers grouped by session">
            {timerError && <div className="hint" role="alert">{timerError}</div>}
            {!timerError && timerGroups.length === 0 && (
              <div className="hint">{timerLoading ? t.loadingHistory : t.noTimers}</div>
            )}
            {timerGroups.map((group) => (
              <section key={group.sessionId} className="file" data-session={group.sessionId}>
                <header><span className="fname">{group.sessionTitle}</span><span className="fdir">{group.sessionId}</span></header>
                <ul className="scheduler-timers">
                  {group.timers.map((timer) => (
                    <li key={timer.id} className="scheduler-timer">
                      <div className="scheduler-timer-title">
                        <span className="scheduler-timer-reason" title={timer.reason}>{timer.reason}</span>
                        <span className="scheduler-timer-kind">{timer.recurring ? t.schedulerRecurring : t.schedulerOnce}</span>
                      </div>
                      <div className="scheduler-timer-details">
                        <span>{timer.id}</span>
                        <span>{timer.nextRunAt
                          ? `${t.schedulerNext}: ${new Date(timer.nextRunAt).toLocaleString()} (${formatSchedulerRemaining(timer.nextRunAt, timerNow)})`
                          : t.schedulerRunning}</span>
                        {timer.recurring && timer.intervalSeconds !== null && <span>Every {formatSchedulerInterval(timer.intervalSeconds)}</span>}
                      </div>
                    </li>
                  ))}
                </ul>
              </section>
            ))}
          </div>
        </div>
      )}

      {activeTab.kind === "delegations" && (
        <div className="cbody">
          <div className="files">
          {delegationGroups.length === 0 ? (
            <div className="hint">{t.noDelegations}</div>
          ) : (
            delegationGroups.map((group) => (
              <section key={group.sessionId} className="file" data-session={group.sessionId}>
                <header>
                  <span className="fname">{group.sessionTitle}</span>
                  <span className="fdir">{group.sessionId}</span>
                </header>
                <table className="diff" aria-label={`Delegation sessions for ${group.sessionTitle}`}>
                  <thead>
                    <tr>
                      <th>Delegation</th>
                      <th>Target</th>
                      <th>Status</th>
                    </tr>
                  </thead>
                  <tbody>
                    {group.delegations.map((del) => (
                      <tr key={del.id}>
                        <td>{del.title}</td>
                        <td>{del.targetSessionId ?? "—"}</td>
                        <td>{del.status}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </section>
            ))
          )}
          </div>
        </div>
      )}

      {activeTab.kind === "files" && (
        <div className="cbody">
          <div className="ftoolbar">
            <span className="froot" title={effectiveBase}>
              {splitPath(effectiveBase).name || effectiveBase || "."}
            </span>
            <button
              type="button"
              className="frefresh"
              aria-label={t.refreshFiles}
              title={t.refreshFiles}
              onClick={refreshTree}
            >
              ↻
            </button>
          </div>
          <div className="ftree-scroll">
            <FolderNodes
              dirPath=""
              dirs={dirs}
              expanded={expanded}
              changedIndex={changedIndex}
              activeFilePath={activeFilePath}
              onToggleDir={toggleDir}
              onOpenFile={openTab}
            />
          </div>
        </div>
      )}

      {activeTab.kind === "file" && (
        <div className="files">
          {(() => {
            const path = activeTab.path;
            const changed = changedIndex.byPath.get(path);
            const cached = fileCache[path];
            const kind = previewKindFor(path);
            const raster = isRasterImageKind(kind);
            if (changed) {
              const mode = fileViewMode[path] ?? "diff";
              const toggle = onReadFile ? (
                <div className="view-mode">
                  <button
                    type="button"
                    className={mode === "diff" ? "on" : undefined}
                    onClick={() => setFileViewMode((prev) => ({ ...prev, [path]: "diff" }))}
                  >
                    {t.diffView}
                  </button>
                  {kind && (
                    <button
                      type="button"
                      className={mode === "preview" ? "on" : undefined}
                      onClick={() => setFileViewMode((prev) => ({ ...prev, [path]: "preview" }))}
                    >
                      {t.previewView}
                    </button>
                  )}
                  {!raster && (
                    <button
                      type="button"
                      className={mode === "source" ? "on" : undefined}
                      onClick={() => setFileViewMode((prev) => ({ ...prev, [path]: "source" }))}
                    >
                      {t.sourceView}
                    </button>
                  )}
                </div>
              ) : undefined;
              return (
                <FileView
                  key={changed.path}
                  entry={changed}
                  base={effectiveBase}
                  modeToggle={toggle}
                  sourceView={
                    mode === "preview" ? (
                      <FilePreview
                        path={path}
                        file={cached?.data}
                        loading={cached?.loading ?? false}
                        error={cached?.error}
                      />
                    ) : mode === "source" ? (
                      <SourceLines
                        path={path}
                        file={cached?.data}
                        loading={cached?.loading ?? false}
                        error={cached?.error}
                      />
                    ) : undefined
                  }
                />
              );
            }
            const { dir, name } = splitPath(path);
            const mode = fileViewMode[path] ?? (kind ? "preview" : "source");
            const toggle = kind && !raster ? (
              <div className="view-mode">
                <button
                  type="button"
                  className={mode === "preview" ? "on" : undefined}
                  onClick={() => setFileViewMode((prev) => ({ ...prev, [path]: "preview" }))}
                >
                  {t.previewView}
                </button>
                <button
                  type="button"
                  className={mode === "source" ? "on" : undefined}
                  onClick={() => setFileViewMode((prev) => ({ ...prev, [path]: "source" }))}
                >
                  {t.sourceView}
                </button>
              </div>
            ) : undefined;
            return (
              <section className="file" data-path={path}>
                <header>
                  <span className="fname">{name}</span>
                  <span className="fdir">{dir}</span>
                  {toggle}
                </header>
                {mode === "preview" ? (
                  <FilePreview
                    path={path}
                    file={cached?.data}
                    loading={cached?.loading ?? false}
                    error={cached?.error}
                  />
                ) : (
                  <SourceLines
                    path={path}
                    file={cached?.data}
                    loading={cached?.loading ?? false}
                    error={cached?.error}
                  />
                )}
              </section>
            );
          })()}
        </div>
      )}
    </aside>
  );
}
