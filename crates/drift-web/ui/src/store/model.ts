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
  Checkpoint,
  DiffTruncation,
  HistoryCursor,
  HistoryPosition,
  ModeState,
  PermissionResolved,
  SessionSummary,
  SessionUpdate,
  SlashCommand,
  ToolContent,
  ToolStatus,
} from "../acp/types";

export type ChatItem =
  /** `at`: wall-clock ms of the message. Absent when nobody knows it. */
  | { readonly kind: "user"; readonly key: string; readonly text: string; readonly at?: number }
  | { readonly kind: "assistant"; readonly key: string; readonly text: string; readonly thought: string; readonly at?: number }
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

/**
 * How much of a session's history this page holds, when the server replayed
 * only the end of it. Absent: `items` is the whole conversation.
 */
export interface HistoryState {
  /** The server has messages older than anything in `items`. */
  readonly hasMore: boolean;
  /** Names the oldest message in `items`: what the page before it is asked for with. */
  readonly cursor: HistoryCursor | null;
  /** A request for the page before is in flight. */
  readonly loading: boolean;
  /** The last such request failed. Nothing is retried until the user asks. */
  readonly failed?: boolean;
  /** Numbers the keys of items put in front, which must not collide with `nextKey`'s. */
  readonly nextKey: number;
}

/** The part of a transcript known to be complete, and the message it ends with. */
export interface SyncPoint {
  readonly cursor: HistoryCursor;
  readonly items: readonly ChatItem[];
  readonly tools: Readonly<Record<string, ToolRecord>>;
  /** The turn running now has been seen from its start, right after `cursor`. */
  readonly following: boolean;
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
  readonly history?: HistoryState;
  /** Where to go on from after a lost connection. Absent until the server has said. */
  readonly synced?: SyncPoint;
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
function appendAssistant(s: SessionState, text: string, field: "text" | "thought", at: number | undefined): SessionState {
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
    ...(at !== undefined && { at }),
  }));
}

function appendUser(s: SessionState, text: string, at: number | undefined): SessionState {
  const last = lastItem(s);
  // A user message arrives as one or more chunks; consecutive chunks are one
  // message. (Two separate prompts are separated by the reply between them.)
  if (last?.kind === "user") {
    return { ...s, items: [...s.items.slice(0, -1), { ...last, text: last.text + text }] };
  }
  return withKey(s, (key) => ({ kind: "user", key, text, ...(at !== undefined && { at }) }));
}

/**
 * The time of a message chunk: what the server recorded, else its arrival. A
 * replayed chunk without one stays undated, since its arrival says nothing.
 */
function timeFor(s: SessionState, at: number | undefined, now: number): number | undefined {
  return at ?? (s.replaying ? undefined : now);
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
      return appendUser(s, update.text, timeFor(s, update.at, now));
    case "agent_chunk":
      return appendAssistant(s, update.text, "text", timeFor(s, update.at, now));
    case "thought_chunk":
      return appendAssistant(s, update.text, "thought", timeFor(s, update.at, now));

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

/** Records where the loaded part of `id`'s history starts, or (`null`) that all of it is loaded. */
export function setHistory(app: AppState, id: string, position: HistoryPosition | null): AppState {
  const s = app.open[id];
  if (!s) return app;
  if (!position) {
    if (!s.history) return app;
    const { history: _all, ...rest } = s;
    return { ...app, open: { ...app.open, [id]: rest } };
  }
  const history: HistoryState = { ...position, loading: false, nextKey: s.history?.nextKey ?? 1 };
  return { ...app, open: { ...app.open, [id]: { ...s, history } } };
}

/** Marks a request for older history as started, finished, or (with `failed`) given up on. */
export function setHistoryLoading(app: AppState, id: string, loading: boolean, failed = false): AppState {
  const s = app.open[id];
  if (!s?.history) return app;
  const { failed: _was, ...history } = s.history;
  return { ...app, open: { ...app.open, [id]: { ...s, history: { ...history, loading, ...(failed && { failed }) } } } };
}

/**
 * Puts a page of older history in front of what a session already shows.
 *
 * The result is what replaying the page and then everything shown would have
 * given, so paging back to the beginning ends with the same transcript a full
 * replay produces. The page is folded on its own, as a replay folds it, then
 * joined on: text on either side of the seam becomes one item where a replay
 * would have made it one, and a tool call the page also knows keeps the place
 * the page saw it in (the earlier one) with everything learnt about it since.
 */
export function prependHistory(
  app: AppState,
  id: string,
  updates: readonly SessionUpdate[],
  position: HistoryPosition,
  now: number,
): AppState {
  const s = app.open[id];
  if (!s?.history) return app;

  let page: SessionState = { ...newSession(id), nextKey: s.history.nextKey, replaying: true };
  for (const update of updates) page = applyUpdate(page, update, now);

  const history: HistoryState = { ...position, loading: false, nextKey: page.nextKey };
  const synced = s.synced && { ...s.synced, ...inFrontOf(id, page, s.synced) };
  const next = { ...s, ...inFrontOf(id, page, s), history, ...(synced && { synced }) };
  return { ...app, open: { ...app.open, [id]: next } };
}

type Transcript = Pick<SessionState, "items" | "tools">;

function inFrontOf(id: string, page: Transcript, shown: Transcript): Transcript {
  const shownKeys = new Map(shown.items.flatMap((item) => (item.kind === "tool" ? [[item.id, item.key] as const] : [])));
  const older = page.items.map((item): ChatItem => ({
    ...item,
    // A call already on screen moves, it is not a new row: it keeps its key.
    key: (item.kind === "tool" && shownKeys.get(item.id)) || item.key.replace(`${id}:`, `${id}:h`),
  }));
  const tools = { ...page.tools };
  for (const [toolId, record] of Object.entries(shown.tools)) {
    const earlier = page.tools[toolId];
    tools[toolId] = earlier ? laterTool(earlier, record) : record;
  }
  return { items: joinItems(older, withoutTools(shown.items, page.tools)), tools };
}

// ---- going on after a lost connection ----------------------------------------------

/** The connection is gone: a turn still running will be seen only in part. */
export function lostTrack(s: SessionState): SessionState {
  return s.synced?.following ? { ...s, synced: { ...s.synced, following: false } } : s;
}

/**
 * Takes in where the server says the history stands. Returns the new state, and
 * whether something was missed that must be asked for.
 *
 * A turn counts as seen in full only if it started right after the last known
 * message; otherwise (another client's prompt, a scheduled turn, a connection
 * made halfway) its end is not taken as proof of anything.
 */
export function reachCheckpoint(app: AppState, id: string, { turn, cursor }: Checkpoint): { app: AppState; missed: boolean } {
  const s = app.open[id];
  if (!s) return { app, missed: false };
  const follows = turn === "started" ? !s.synced || cursor.index === s.synced.cursor.index + 1 : !!s.synced?.following;
  if (!follows) {
    return { app: { ...app, open: { ...app.open, [id]: lostTrack(s) } }, missed: turn === "ended" };
  }
  const synced: SyncPoint = { cursor, items: s.items, tools: s.tools, following: turn === "started" };
  return { app: { ...app, open: { ...app.open, [id]: { ...s, synced } } }, missed: false };
}

/**
 * Goes on from the last known message: everything up to it stays exactly as it
 * is on screen, and what came after is brought up to date. With `resumed` false
 * the messages are not a continuation but the newest page, and stand alone.
 */
export function catchUp(
  app: AppState,
  id: string,
  loaded: { resumed: boolean; updates: readonly SessionUpdate[]; end: HistoryCursor | null },
  now: number,
): AppState {
  const s = app.open[id];
  if (!s) return app;
  const base: Transcript = loaded.resumed && s.synced ? s.synced : { items: [], tools: {} };
  let next: SessionState = { ...s, items: base.items, tools: base.tools, replaying: true };
  for (const update of loaded.updates) next = applyUpdate(next, update, now);

  const known = s.synced?.items.length ?? 0;
  // Compared from the last known item on: text that followed may have joined it.
  const from = loaded.resumed ? Math.max(0, known - 1) : 0;
  const { items, extra } = settle(s.items.slice(from), next.items.slice(from), s.tools, next.tools);
  const complete = [...next.items.slice(0, from), ...items];
  // A call seen to finish while the messages were on their way is not running again.
  const tools = Object.fromEntries(Object.entries(next.tools).map(([toolId, record]) => {
    const seen = s.tools[toolId];
    return [toolId, seen && seen.status !== "in_progress" && record.status === "in_progress" ? seen : record];
  }));
  const synced: SyncPoint | undefined = loaded.end
    ? { cursor: loaded.end, items: complete, tools, following: false }
    : undefined;
  const { synced: _old, ...rest } = next;
  return {
    ...app,
    open: { ...app.open, [id]: {
      ...rest,
      items: [...complete, ...(loaded.resumed ? extra : [])],
      tools: loaded.resumed ? { ...s.tools, ...tools } : tools,
      replaying: false,
      ...(synced && { synced }),
    } },
  };
}

/**
 * Matches rows on screen with the rows that should be there. A row that is
 * right is kept as it is, and one that has only grown keeps its key, so neither
 * is drawn anew. `extra` are rows on screen beyond the messages the server has
 * recorded -- the reply it is writing right now -- which stay, provided all
 * before them agrees.
 */
function settle(
  shown: readonly ChatItem[],
  right: readonly ChatItem[],
  shownTools: Readonly<Record<string, ToolRecord>>,
  rightTools: Readonly<Record<string, ToolRecord>>,
): { items: ChatItem[]; extra: readonly ChatItem[] } {
  let agrees = true;
  const items = right.map((item, i): ChatItem => {
    const old = shown[i];
    if (!old || old.kind !== item.kind) {
      agrees &&= !old;
      return item;
    }
    if (old.kind === "tool" && item.kind === "tool") {
      agrees &&= old.id === item.id && !!shownTools[old.id] && !!rightTools[item.id];
      return old.id === item.id ? old : item;
    }
    const [a, b] = [textOf(old), textOf(item)];
    if (a === b) return old;
    agrees &&= a.startsWith(b) || b.startsWith(a);
    return { ...item, key: old.key };
  });
  // Rows moved out of step can bring one key twice; the first keeps it.
  const seen = new Set<string>();
  const unique = items.map((item, i) => {
    const key = seen.has(item.key) ? right[i]!.key : item.key;
    seen.add(key);
    return key === item.key ? item : { ...item, key };
  });
  return { items: unique, extra: agrees ? shown.slice(right.length) : [] };
}

function textOf(item: ChatItem): string {
  return item.kind === "tool" ? item.id : item.kind === "user" ? item.text : `${item.thought}\u0000${item.text}`;
}

/**
 * What is known of a tool call from an older page and then from what was shown:
 * the later word wins, except where it is only a default filled in for a call
 * whose start had not been seen.
 */
function laterTool(earlier: ToolRecord, shown: ToolRecord): ToolRecord {
  return {
    ...earlier,
    ...shown,
    title: shown.title !== shown.id ? shown.title : earlier.title,
    toolKind: shown.toolKind !== "other" ? shown.toolKind : earlier.toolKind,
    status: shown.status !== "in_progress" ? shown.status : earlier.status,
    input: shown.input ?? earlier.input,
    output: shown.output !== undefined ? shown.output : earlier.output,
    content: shown.content.length > 0 ? shown.content : earlier.content,
    startedAt: earlier.startedAt,
  };
}

function sameText(a: ChatItem | undefined, b: ChatItem | undefined): boolean {
  return !!a && !!b && a.kind === b.kind && a.kind !== "tool";
}

/** `a` and `b`, two pieces of one message, as the one item a replay makes of them. */
function mergeText(a: ChatItem, b: ChatItem): ChatItem {
  // One message again: it keeps the time it started.
  if (a.kind === "assistant" && b.kind === "assistant") {
    return { ...b, ...(a.at !== undefined && { at: a.at }), text: a.text + b.text, thought: a.thought + b.thought };
  }
  return a.kind === "user" && b.kind === "user" ? { ...b, ...(a.at !== undefined && { at: a.at }), text: a.text + b.text } : b;
}

/**
 * `items` without the rows of the tool calls in `moved`. Text on either side of
 * a row taken out is one message that the row had split, and becomes one item
 * again. Items that were neighbours to begin with are left as they are.
 */
function withoutTools(items: readonly ChatItem[], moved: Readonly<Record<string, ToolRecord>>): ChatItem[] {
  const out: ChatItem[] = [];
  let gap = false;
  for (const item of items) {
    if (item.kind === "tool" && moved[item.id]) {
      gap = true;
      continue;
    }
    const last = out[out.length - 1];
    if (gap && last && sameText(last, item)) out[out.length - 1] = mergeText(last, item);
    else out.push(item);
    gap = false;
  }
  return out;
}

/** `older` followed by `newer`, with the two items at the seam made one if a replay would have. */
function joinItems(older: readonly ChatItem[], newer: readonly ChatItem[]): readonly ChatItem[] {
  const last = older[older.length - 1];
  const first = newer[0];
  if (!last || !first || !sameText(last, first)) return [...older, ...newer];
  // The piece already on screen keeps its key: it is the row the reader was looking at.
  return [...older.slice(0, -1), mergeText(last, first), ...newer.slice(1)];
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
export function addLocalUserMessage(app: AppState, id: string, text: string, at = Date.now()): AppState {
  const s = app.open[id];
  if (!s) return app;
  return { ...app, open: { ...app.open, [id]: withKey(s, (key) => ({ kind: "user", key, text, at })) } };
}

export function removeSession(app: AppState, id: string): AppState {
  const closed = closeTab(app, id);
  return {
    ...closed,
    sessions: app.sessions.filter((s) => s.id !== id),
  };
}
