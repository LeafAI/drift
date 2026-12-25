import type { ThinkingLevel } from "../acp/client";
/**
 * The UI's state, and the pure function that folds protocol updates into it.
 *
 * Everything here is data in, data out: no sockets, no React, no clocks. The
 * transport feeds `applyUpdate`; the components only read the result. That is
 * what makes the hard part -- a session being replayed on load, then updated
 * live, without anything appearing twice or out of order -- testable.
 */

import type {
  DiffTruncation,
  ModeState,
  PermissionResolved,
  SessionSummary,
  SessionUpdate,
  SlashCommand,
  ToolContent,
  ToolStatus,
} from "../acp/types";

export type ChatItem =
  | { readonly kind: "user"; readonly key: string; readonly text: string }
  | { readonly kind: "assistant"; readonly key: string; readonly text: string; readonly thought: string }
  | { readonly kind: "tool"; readonly key: string; readonly id: string };

export interface ToolRecord {
  readonly id: string;
  readonly title: string;
  readonly toolKind: string;
  readonly status: ToolStatus;
  readonly input?: unknown;
  readonly output?: unknown;
  readonly content: readonly ToolContent[];
  readonly truncation?: DiffTruncation;
  /** Set for a call a `code_exec` script made: the script call it is nested under. */
  readonly parentId?: string;
  /** Wall-clock ms when the call was first seen, for a running timer. */
  readonly startedAt: number;
}

export interface Usage {
  readonly used: number;
  readonly size: number;
}

export interface QueuedPrompt {
  readonly clientId: string;
  readonly text: string;
  readonly requestId: string | null;
  readonly promoting?: boolean;
  readonly removing?: boolean;
}

export interface SessionState {
  readonly id: string;
  readonly title: string;
  readonly items: readonly ChatItem[];
  readonly tools: Readonly<Record<string, ToolRecord>>;
  readonly modes: ModeState | null;
  readonly commands: readonly SlashCommand[];
  readonly usage: Usage | null;
  /** True from loading a session until its history has finished replaying. */
  readonly replaying: boolean;
  /** True while a prompt is in flight. */
  readonly busy: boolean;
  readonly pending?: number;
  readonly queued?: readonly QueuedPrompt[];
  readonly thinkingLevel?: ThinkingLevel | null;
  readonly nextKey: number;
}

export interface AppState {
  readonly sessions: readonly SessionSummary[];
  readonly activeId: string | null;
  /** Open sessions by id. */
  readonly open: Readonly<Record<string, SessionState>>;
  /** Tab display order for open sessions. */
  readonly openOrder: readonly string[];
  readonly approvalsSettled: Readonly<Record<string, PermissionResolved>>;
}

export const emptyApp: AppState = { sessions: [], activeId: null, open: {}, openOrder: [], approvalsSettled: {} };

export function newSession(id: string, title = "Untitled"): SessionState {
  return {
    id,
    title,
    items: [],
    tools: {},
    modes: null,
    commands: [],
    usage: null,
    replaying: false,
    busy: false,
    nextKey: 1,
  };
}

function withKey(s: SessionState, make: (key: string) => ChatItem): SessionState {
  const key = `${s.id}:${s.nextKey}`;
  return { ...s, items: [...s.items, make(key)], nextKey: s.nextKey + 1 };
}

function lastItem(s: SessionState): ChatItem | undefined {
  return s.items[s.items.length - 1];
}

/**
 * Appends streamed text to the last assistant message, or starts one.
 * A chunk after a tool call or a user message starts a new message, so the
 * transcript keeps the order things happened in.
 */
function appendAssistant(s: SessionState, text: string, field: "text" | "thought"): SessionState {
  const last = lastItem(s);
  if (last?.kind === "assistant") {
    const grown: ChatItem = { ...last, [field]: last[field] + text };
    return { ...s, items: [...s.items.slice(0, -1), grown] };
  }
  return withKey(s, (key) => ({
    kind: "assistant",
    key,
    text: field === "text" ? text : "",
    thought: field === "thought" ? text : "",
  }));
}

function appendUser(s: SessionState, text: string): SessionState {
  const last = lastItem(s);
  // A user message arrives as one or more chunks; consecutive chunks are one
  // message. (Two separate prompts are separated by the reply between them.)
  if (last?.kind === "user") {
    return { ...s, items: [...s.items.slice(0, -1), { ...last, text: last.text + text }] };
  }
  return withKey(s, (key) => ({ kind: "user", key, text }));
}

/**
 * Folds one update into a session.
 *
 * Tool calls are keyed by id: a `tool_call` for an id already known (as happens
 * when a session's history is replayed over a connection that already showed
 * it live) updates the existing record instead of adding a second row, and a
 * `tool_call_update` can arrive before or without its `tool_call`.
 */
export function applyUpdate(s: SessionState, update: SessionUpdate, now: number): SessionState {
  switch (update.kind) {
    case "user_chunk":
      return appendUser(s, update.text);
    case "agent_chunk":
      return appendAssistant(s, update.text, "text");
    case "thought_chunk":
      return appendAssistant(s, update.text, "thought");

    case "tool_call": {
      const known = s.tools[update.id];
      const record: ToolRecord = {
        id: update.id,
        title: update.title,
        toolKind: update.toolKind,
        // A later `completed` must not be undone by a replayed `in_progress`.
        status: known && known.status !== "in_progress" ? known.status : update.status,
        input: update.rawInput,
        output: known?.output,
        content: known?.content ?? [],
        ...(known?.truncation && { truncation: known.truncation }),
        ...((update.parentId ?? known?.parentId) && { parentId: (update.parentId ?? known?.parentId) as string }),
        startedAt: known?.startedAt ?? now,
      };
      const next = { ...s, tools: { ...s.tools, [update.id]: record } };
      return known ? next : withKey(next, (key) => ({ kind: "tool", key, id: update.id }));
    }

    case "tool_call_update": {
      const known = s.tools[update.id];
      const record: ToolRecord = {
        id: update.id,
        title: update.title ?? known?.title ?? update.id,
        toolKind: known?.toolKind ?? "other",
        status: update.status ?? known?.status ?? "in_progress",
        input: known?.input,
        output: update.rawOutput !== undefined ? update.rawOutput : known?.output,
        content: update.content ?? known?.content ?? [],
        ...((update.truncation ?? known?.truncation) && { truncation: (update.truncation ?? known?.truncation) as DiffTruncation }),
        ...((update.parentId ?? known?.parentId) && { parentId: (update.parentId ?? known?.parentId) as string }),
        startedAt: known?.startedAt ?? now,
      };
      const next = { ...s, tools: { ...s.tools, [update.id]: record } };
      return known ? next : withKey(next, (key) => ({ kind: "tool", key, id: update.id }));
    }

    case "commands":
      return { ...s, commands: update.commands };
    case "mode":
      return s.modes ? { ...s, modes: { ...s.modes, current: update.modeId } } : s;
    case "title":
      return update.title.trim() ? { ...s, title: update.title } : s;
    case "usage":
      return { ...s, usage: { used: update.used, size: update.size } };
    case "permission_resolved":
      return s; // handled at the app level
  }
}

// ---- app level ------------------------------------------------------------------

export function setSessionList(app: AppState, sessions: readonly SessionSummary[]): AppState {
  const sorted = [...sessions].sort((a, b) => {
    const delta = Date.parse(b.updatedAt) - Date.parse(a.updatedAt);
    return delta || b.updatedAt.localeCompare(a.updatedAt) || a.id.localeCompare(b.id);
  });
  if (sorted.length === app.sessions.length && sorted.every((s, i) => {
    const old = app.sessions[i]!;
    return s.id === old.id && s.title === old.title && s.cwd === old.cwd &&
      s.updatedAt === old.updatedAt && s.active === old.active && s.running === old.running && s.delegate === old.delegate &&
      s.delegation?.status === old.delegation?.status;
  })) return app;

  // Keep tab captions in sync without replacing transcripts or draft state.
  const open = { ...app.open };
  for (const s of sorted) {
    const tab = open[s.id];
    if (tab && tab.title !== s.title) open[s.id] = { ...tab, title: s.title };
  }
  return { ...app, open, sessions: sorted };
}

function withTab(order: readonly string[], id: string): readonly string[] {
  return order.includes(id) ? order : [...order, id];
}

export function openSession(app: AppState, id: string, title?: string): AppState {
  const existing = app.open[id];
  const known = app.sessions.find((x) => x.id === id);
  const base = existing ?? newSession(id, title ?? known?.title ?? "Untitled");
  return { ...app, activeId: id, open: { ...app.open, [id]: base }, openOrder: withTab(app.openOrder, id) };
}

/** Switches to a session that is already open in memory without replaying its history. */
export function activateSession(app: AppState, id: string): AppState {
  if (!app.open[id]) return app;
  return { ...app, activeId: id, openOrder: withTab(app.openOrder, id) };
}

/** Closes an open session tab without deleting the session from the server. */
export function closeTab(app: AppState, id: string): AppState {
  if (!app.open[id] && !app.openOrder.includes(id)) return app;
  const idx = app.openOrder.indexOf(id);
  const { [id]: _gone, ...open } = app.open;
  const openOrder = app.openOrder.filter((x) => x !== id);
  const activeId =
    app.activeId === id
      ? (openOrder[Math.min(idx < 0 ? openOrder.length : idx, openOrder.length - 1)] ?? null)
      : app.activeId;
  return { ...app, open, openOrder, activeId };
}

/** Starts a load: history is about to be replayed, so start from a clean transcript. */
export function beginReplay(app: AppState, id: string, activate = true): AppState {
  const existing = app.open[id] ?? newSession(id, app.sessions.find((x) => x.id === id)?.title);
  // History is replayed in full, so drop what we had rather than merge into it.
  const fresh: SessionState = { ...newSession(id, existing.title), modes: existing.modes, commands: existing.commands, replaying: true };
  const activeId = activate || app.activeId === null ? id : app.activeId;
  return { ...app, activeId, open: { ...app.open, [id]: fresh }, openOrder: withTab(app.openOrder, id) };
}

export function endReplay(app: AppState, id: string): AppState {
  const s = app.open[id];
  return s ? { ...app, open: { ...app.open, [id]: { ...s, replaying: false } } } : app;
}

export function applyToSession(app: AppState, id: string, update: SessionUpdate, now: number): AppState {
  if (update.kind === "permission_resolved") {
    return { ...app, approvalsSettled: { ...app.approvalsSettled, [update.resolved.approvalId]: update.resolved } };
  }
  const s = app.open[id];
  if (!s) return app; // an update for a session we are not showing
  const next = applyUpdate(s, update, now);
  const withTitle =
    update.kind === "title"
      ? { ...app, sessions: app.sessions.map((x) => (x.id === id ? { ...x, title: next.title } : x)) }
      : app;
  return { ...withTitle, open: { ...withTitle.open, [id]: next } };
}

export function setBusy(app: AppState, id: string, busy: boolean, pending = 0): AppState {
  const s = app.open[id];
  return s ? { ...app, open: { ...app.open, [id]: { ...s, busy, pending } } } : app;
}

function updateQueued(app: AppState, id: string, update: (queued: readonly QueuedPrompt[]) => readonly QueuedPrompt[]): AppState {
  const s = app.open[id];
  return s ? { ...app, open: { ...app.open, [id]: { ...s, queued: update(s.queued ?? []) } } } : app;
}

export function addQueuedPrompt(app: AppState, id: string, clientId: string, text: string): AppState {
  return updateQueued(app, id, q => [...q, { clientId, text, requestId: null }]);
}

export function queueProgress(app: AppState, id: string, clientId: string, status: "queued" | "started", requestId: string | null): AppState {
  const entry = app.open[id]?.queued?.find(p => p.clientId === clientId);
  if (!entry) return app;
  if (status === "queued") return updateQueued(app, id, q => q.map(p => p.clientId === clientId ? { ...p, requestId } : p));
  return addLocalUserMessage(removeQueuedPrompt(app, id, clientId), id, entry.text);
}

export function removeQueuedPrompt(app: AppState, id: string, clientId: string): AppState {
  return updateQueued(app, id, q => q.filter(p => p.clientId !== clientId));
}

export function setPromoting(app: AppState, id: string, requestId: string, promoting: boolean, promoted = false): AppState {
  return updateQueued(app, id, q => {
    const entry = q.find(p => p.requestId === requestId);
    if (!entry) return q;
    const updated = { ...entry, promoting };
    return promoted ? [updated, ...q.filter(p => p !== entry)] : q.map(p => p === entry ? updated : p);
  });
}

export function setRemoving(app: AppState, id: string, requestId: string, removing: boolean, removed = false): AppState {
  return updateQueued(app, id, q => {
    const entry = q.find(p => p.requestId === requestId);
    if (!entry) return q;
    return removed ? q.filter(p => p !== entry) : q.map(p => p === entry ? { ...entry, removing } : p);
  });
}

export function setThinkingLevel(app: AppState, id: string, thinkingLevel: ThinkingLevel | null): AppState {
  const s = app.open[id];
  return s ? { ...app, open: { ...app.open, [id]: { ...s, thinkingLevel } } } : app;
}

export function setModes(app: AppState, id: string, modes: ModeState | null): AppState {
  const s = app.open[id];
  return s && modes ? { ...app, open: { ...app.open, [id]: { ...s, modes } } } : app;
}

/** Adds the user's own message the moment it is sent, before the server echoes anything. */
export function addLocalUserMessage(app: AppState, id: string, text: string): AppState {
  const s = app.open[id];
  if (!s) return app;
  return { ...app, open: { ...app.open, [id]: withKey(s, (key) => ({ kind: "user", key, text })) } };
}

export function removeSession(app: AppState, id: string): AppState {
  const closed = closeTab(app, id);
  return {
    ...closed,
    sessions: app.sessions.filter((s) => s.id !== id),
  };
}
