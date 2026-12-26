/**
 * The slice of the Agent Client Protocol this UI understands, plus drift's own
 * `_meta` conventions.
 *
 * Everything is parsed defensively into these shapes by hand rather than
 * validated against a strict schema: a field we do not know is ignored and an
 * update kind we do not know is skipped, so a newer server never breaks an
 * older page. Anything missing or mistyped degrades to a default instead of
 * throwing.
 */

export type Json = null | boolean | number | string | Json[] | { [k: string]: Json };

export function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

const str = (v: unknown): string | undefined => (typeof v === "string" ? v : undefined);

// ---- sessions ---------------------------------------------------------------

export interface SessionSummary {
  readonly id: string;
  readonly title: string;
  readonly cwd: string;
  /** ISO-8601, or "" when the server did not say. */
  readonly updatedAt: string;
  /** Whether the session is currently opened/active in memory on the server (`_meta.active`). */
  readonly active?: boolean;
  /** Server-owned work, including queued prompts from a previous socket. */
  readonly running?: boolean;
  /** A `delegate` sub-session (`_meta.delegate`): opened only on request, never closed by a tab. */
  readonly delegate?: boolean;
  /** Live state of a delegation (`_meta.delegation`). */
  readonly delegation?: { readonly parentSessionId: string; readonly status: string; readonly prompt: string };
}

export function parseSessionList(result: unknown): SessionSummary[] {
  if (!isRecord(result) || !Array.isArray(result.sessions)) return [];
  const out: SessionSummary[] = [];
  for (const raw of result.sessions) {
    if (!isRecord(raw)) continue;
    const id = str(raw.sessionId);
    if (!id) continue;
    const active = isRecord(raw._meta) && typeof raw._meta.active === "boolean" ? raw._meta.active : undefined;
    out.push({
      id,
      title: str(raw.title)?.trim() || "Untitled",
      cwd: str(raw.cwd) ?? "",
      updatedAt: str(raw.updatedAt) ?? "",
      ...(active !== undefined && { active }),
      ...(isRecord(raw._meta) && typeof raw._meta.running === "boolean" && { running: raw._meta.running }),
      ...(isRecord(raw._meta) && raw._meta.delegate === true && { delegate: true }),
      ...(isRecord(raw._meta) && isRecord(raw._meta.delegation) && { delegation: {
        parentSessionId: str(raw._meta.delegation.parentSessionId) ?? "",
        status: str(raw._meta.delegation.status) ?? "unknown",
        prompt: str(raw._meta.delegation.prompt) ?? "",
      } }),
    });
  }
  return out;
}

// ---- modes ------------------------------------------------------------------

export interface ModeInfo {
  readonly id: string;
  readonly name: string;
  readonly description: string;
}

export interface ModeState {
  readonly current: string;
  readonly available: readonly ModeInfo[];
}

export function parseModes(raw: unknown): ModeState | null {
  if (!isRecord(raw)) return null;
  const current = str(raw.currentModeId);
  if (!current || !Array.isArray(raw.availableModes)) return null;
  const available: ModeInfo[] = [];
  for (const m of raw.availableModes) {
    if (!isRecord(m)) continue;
    const id = str(m.id);
    if (id) available.push({ id, name: str(m.name) ?? id, description: str(m.description) ?? "" });
  }
  return { current, available };
}

// ---- tool calls ---------------------------------------------------------------

export type ToolStatus = "pending" | "in_progress" | "completed" | "failed";

export type ToolContent =
  | { readonly type: "text"; readonly text: string }
  | {
      readonly type: "diff";
      readonly path: string;
      /** Absent for a file the call created. */
      readonly oldText?: string;
      readonly newText: string;
    };

/** drift's note that a change was too large to send (`_meta.diff`). */
export interface DiffTruncation {
  readonly path: string;
  readonly oldBytes: number | null;
  readonly newBytes: number;
}

export function parseToolStatus(v: unknown): ToolStatus | undefined {
  return v === "pending" || v === "in_progress" || v === "completed" || v === "failed" ? v : undefined;
}

export function parseToolContent(raw: unknown): ToolContent[] {
  if (!Array.isArray(raw)) return [];
  const out: ToolContent[] = [];
  for (const c of raw) {
    if (!isRecord(c)) continue;
    if (c.type === "diff") {
      const path = str(c.path);
      const newText = str(c.newText);
      if (path === undefined || newText === undefined) continue;
      const oldText = str(c.oldText);
      out.push(oldText === undefined ? { type: "diff", path, newText } : { type: "diff", path, oldText, newText });
    } else if (c.type === "content" && isRecord(c.content) && c.content.type === "text") {
      const text = str(c.content.text);
      if (text !== undefined) out.push({ type: "text", text });
    }
  }
  return out;
}

/** The script call a nested call was made from, if `_meta` names one. */
export function parseParentId(meta: unknown): string | undefined {
  if (!isRecord(meta)) return undefined;
  const id = meta.parentToolCallId;
  return typeof id === "string" && id !== "" ? id : undefined;
}

export function parseDiffTruncation(meta: unknown): DiffTruncation | undefined {
  if (!isRecord(meta) || !isRecord(meta.diff) || meta.diff.truncated !== true) return undefined;
  const path = str(meta.diff.path);
  const newBytes = meta.diff.newBytes;
  if (path === undefined || typeof newBytes !== "number") return undefined;
  const oldBytes = typeof meta.diff.oldBytes === "number" ? meta.diff.oldBytes : null;
  return { path, oldBytes, newBytes };
}

/**
 * The model-facing result of a tool call. drift sends `rawOutput` as the tool's
 * JSON *encoded as a string*; decode it when it is JSON, show it as text when
 * it is not.
 */
export function decodeRawOutput(raw: unknown): unknown {
  if (typeof raw !== "string") return raw;
  try {
    return JSON.parse(raw) as unknown;
  } catch {
    return raw;
  }
}

// ---- history paging ---------------------------------------------------------------

/**
 * Names one message of a session: the oldest one this page already has. Made by
 * the server and handed back to it unchanged (`_meta.history.cursor`).
 */
export interface HistoryCursor {
  readonly index: number;
  readonly ts: string;
  readonly digest: string;
}

/** Where a page of history lies: whether anything is before it, and how to ask for that. */
export interface HistoryPosition {
  readonly hasMore: boolean;
  readonly cursor: HistoryCursor | null;
}

export function parseHistoryCursor(raw: unknown): HistoryCursor | null {
  if (!isRecord(raw)) return null;
  const { index, ts, digest } = raw;
  if (typeof index !== "number" || !Number.isInteger(index) || index < 0) return null;
  if (typeof ts !== "string" || typeof digest !== "string" || !ts || !digest) return null;
  return { index, ts, digest };
}

/**
 * Reads the paging details of a `session/load` response (`_meta.history`) or of a
 * `_cc.leafai/session/history` result. `null` when there are none: a server that
 * does not page sent the whole history.
 */
export function parseHistoryPosition(raw: unknown): HistoryPosition | null {
  if (!isRecord(raw) || typeof raw.hasMore !== "boolean") return null;
  const cursor = parseHistoryCursor(raw.cursor);
  // Without a cursor there is no way to ask for more, whatever the flag says.
  return { hasMore: raw.hasMore && cursor !== null, cursor };
}

/**
 * Where a session's history stands as a turn starts (told to the client whose
 * prompt it is) and ends (told to everyone): `_cc.leafai/session/checkpoint`.
 */
export interface Checkpoint {
  readonly turn: "started" | "ended";
  readonly cursor: HistoryCursor;
}

export function parseCheckpoint(params: unknown): { sessionId: string; checkpoint: Checkpoint } | null {
  if (!isRecord(params) || typeof params.sessionId !== "string") return null;
  const cursor = parseHistoryCursor(params.cursor);
  const { turn } = params;
  if (!cursor || (turn !== "started" && turn !== "ended")) return null;
  return { sessionId: params.sessionId, checkpoint: { turn, cursor } };
}

// ---- session updates ------------------------------------------------------------

export type SessionUpdate =
  | { readonly kind: "user_chunk"; readonly text: string; readonly at?: number }
  | { readonly kind: "agent_chunk"; readonly text: string; readonly at?: number }
  | { readonly kind: "thought_chunk"; readonly text: string; readonly at?: number }
  | {
      readonly kind: "tool_call";
      readonly id: string;
      readonly title: string;
      readonly toolKind: string;
      readonly status: ToolStatus;
      readonly rawInput?: unknown;
      /** The `code_exec` call whose script made this one (`_meta.parentToolCallId`). */
      readonly parentId?: string;
    }
  | {
      readonly kind: "tool_call_update";
      readonly id: string;
      readonly title?: string;
      readonly status?: ToolStatus;
      readonly content?: ToolContent[];
      readonly rawOutput?: unknown;
      readonly truncation?: DiffTruncation;
      readonly parentId?: string;
    }
  | { readonly kind: "commands"; readonly commands: readonly SlashCommand[] }
  | { readonly kind: "mode"; readonly modeId: string }
  | { readonly kind: "title"; readonly title: string }
  | { readonly kind: "usage"; readonly used: number; readonly size: number }
  | { readonly kind: "permission_resolved"; readonly resolved: PermissionResolved };

export interface SlashCommand {
  readonly name: string;
  readonly description: string;
  readonly hint?: string;
}

/** drift's `_meta.permissionResolved`: an approval prompt was settled. */
export interface PermissionResolved {
  readonly approvalId: string;
  readonly outcome: "answered" | "cancelled" | "expired" | "dismissed";
  readonly optionId?: string;
}

function textOf(content: unknown): string {
  return isRecord(content) && content.type === "text" ? (str(content.text) ?? "") : "";
}

export function parsePermissionResolved(meta: unknown): PermissionResolved | undefined {
  if (!isRecord(meta) || !isRecord(meta.permissionResolved)) return undefined;
  const r = meta.permissionResolved;
  const approvalId = str(r.approvalId);
  const outcome = r.outcome;
  if (!approvalId) return undefined;
  if (outcome !== "answered" && outcome !== "cancelled" && outcome !== "expired" && outcome !== "dismissed") {
    return undefined;
  }
  const optionId = str(r.optionId);
  return optionId === undefined ? { approvalId, outcome } : { approvalId, outcome, optionId };
}

/** When a replayed message was recorded, if the server said. */
function timeOf(meta: unknown): { at?: number } {
  const at = isRecord(meta) ? Date.parse(str(meta["cc.leafai/timestamp"]) ?? "") : NaN;
  return Number.isNaN(at) ? {} : { at };
}

/**
 * Parses a `session/update` notification's params. `null` for a kind this UI
 * does not know (so it is skipped) or for params with no usable update.
 *
 * `_meta.permissionResolved` rides on the *notification* (not the update) and
 * takes precedence: it carries no other information, and a client must not
 * mistake the empty `session_info_update` carrying it for a title change.
 */
export function parseSessionUpdate(params: unknown): { sessionId: string; update: SessionUpdate } | null {
  if (!isRecord(params)) return null;
  const sessionId = str(params.sessionId);
  const u = params.update;
  if (!sessionId || !isRecord(u)) return null;

  const resolved = parsePermissionResolved(params._meta);
  if (resolved) return { sessionId, update: { kind: "permission_resolved", resolved } };

  switch (u.sessionUpdate) {
    case "user_message_chunk":
      return { sessionId, update: { kind: "user_chunk", text: textOf(u.content), ...timeOf(u._meta) } };
    case "agent_message_chunk":
      return { sessionId, update: { kind: "agent_chunk", text: textOf(u.content), ...timeOf(u._meta) } };
    case "agent_thought_chunk":
      return { sessionId, update: { kind: "thought_chunk", text: textOf(u.content), ...timeOf(u._meta) } };
    case "tool_call": {
      const id = str(u.toolCallId);
      if (!id) return null;
      const parentId = parseParentId(u._meta);
      return {
        sessionId,
        update: {
          kind: "tool_call",
          id,
          title: str(u.title) ?? id,
          toolKind: str(u.kind) ?? "other",
          status: parseToolStatus(u.status) ?? "in_progress",
          rawInput: u.rawInput,
          ...(parentId && { parentId }),
        },
      };
    }
    case "tool_call_update": {
      const id = str(u.toolCallId);
      if (!id) return null;
      const status = parseToolStatus(u.status);
      const truncation = parseDiffTruncation(u._meta);
      const parentId = parseParentId(u._meta);
      return {
        sessionId,
        update: {
          kind: "tool_call_update",
          id,
          ...(parentId && { parentId }),
          ...(str(u.title) !== undefined && { title: str(u.title) as string }),
          ...(status && { status }),
          ...(Array.isArray(u.content) && { content: parseToolContent(u.content) }),
          ...(u.rawOutput !== undefined && { rawOutput: u.rawOutput }),
          ...(truncation && { truncation }),
        },
      };
    }
    case "available_commands_update": {
      const commands: SlashCommand[] = [];
      if (Array.isArray(u.availableCommands)) {
        for (const c of u.availableCommands) {
          if (!isRecord(c)) continue;
          const name = str(c.name);
          if (!name) continue;
          const hint = isRecord(c.input) ? str(c.input.hint) : undefined;
          commands.push({ name, description: str(c.description) ?? "", ...(hint && { hint }) });
        }
      }
      return { sessionId, update: { kind: "commands", commands } };
    }
    case "current_mode_update": {
      const modeId = str(u.currentModeId);
      return modeId ? { sessionId, update: { kind: "mode", modeId } } : null;
    }
    case "session_info_update": {
      const title = str(u.title);
      return title !== undefined ? { sessionId, update: { kind: "title", title } } : null;
    }
    case "usage_update": {
      const used = u.used;
      const size = u.size;
      return typeof used === "number" && typeof size === "number"
        ? { sessionId, update: { kind: "usage", used, size } }
        : null;
    }
    default:
      return null;
  }
}
