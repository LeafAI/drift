import type { SessionSummary } from "../acp/types";
import type { SessionState, ToolRecord } from "../store/model";

export interface PlanItemRow {
  readonly id: string;
  readonly text: string;
  readonly status: string;
}

export interface SessionPlanGroup {
  readonly sessionId: string;
  readonly sessionTitle: string;
  readonly items: readonly PlanItemRow[];
}

export interface TaskRow {
  readonly id: string;
  readonly title: string;
  readonly kind: string;
  readonly status: string;
}

export interface SessionTaskGroup {
  readonly sessionId: string;
  readonly sessionTitle: string;
  readonly tasks: readonly TaskRow[];
}

export interface DelegationRow {
  readonly id: string;
  readonly title: string;
  readonly status: string;
  readonly targetSessionId?: string;
  readonly prompt?: string;
}

export interface SessionDelegationGroup {
  readonly sessionId: string;
  readonly sessionTitle: string;
  readonly delegations: readonly DelegationRow[];
}

function asRecord(v: unknown): Record<string, unknown> | null {
  return v !== null && typeof v === "object" && !Array.isArray(v)
    ? (v as Record<string, unknown>)
    : null;
}

function extractPlanItems(tool: ToolRecord): PlanItemRow[] {
  const name = `${tool.title} ${tool.toolKind ?? ""}`.toLowerCase();
  const isPlanTool =
    name.includes("plan") || name.includes("todo") || name.includes("checklist");
  const input = asRecord(tool.input);
  const rawList =
    input && Array.isArray(input.items)
      ? input.items
      : input && Array.isArray(input.todos)
        ? input.todos
        : input && Array.isArray(input.plan)
          ? input.plan
          : null;

  if (!isPlanTool && !rawList) return [];

  if (rawList) {
    return rawList.map((entry, idx) => {
      const rec = asRecord(entry);
      const id =
        rec && typeof rec.id === "string" && rec.id.length > 0
          ? rec.id
          : `${tool.id}:${idx + 1}`;
      const text =
        rec && typeof rec.text === "string"
          ? rec.text
          : rec && typeof rec.title === "string"
            ? rec.title
            : rec && typeof rec.content === "string"
              ? rec.content
              : String(entry);
      const status =
        rec && typeof rec.status === "string" && rec.status.length > 0
          ? rec.status
          : tool.status;
      return { id, text, status };
    });
  }

  return [{ id: tool.id, text: tool.title || tool.id, status: tool.status }];
}

export function groupPlanItemsBySession(
  sessions: readonly SessionState[],
): SessionPlanGroup[] {
  const groups: SessionPlanGroup[] = [];
  for (const s of sessions) {
    const items: PlanItemRow[] = [];
    for (const item of s.items) {
      if (item.kind !== "tool") continue;
      const tool = s.tools[item.id];
      if (!tool) continue;
      items.push(...extractPlanItems(tool));
    }
    if (items.length > 0) {
      groups.push({
        sessionId: s.id,
        sessionTitle: s.title || s.id,
        items,
      });
    }
  }
  return groups;
}

export function groupTasksBySession(
  sessions: readonly SessionState[],
): SessionTaskGroup[] {
  const groups: SessionTaskGroup[] = [];
  for (const s of sessions) {
    const tasks: TaskRow[] = [];
    for (const item of s.items) {
      if (item.kind !== "tool") continue;
      const tool = s.tools[item.id];
      if (!tool) continue;
      const name = `${tool.title} ${tool.toolKind ?? ""}`.toLowerCase();
      const isTask =
        tool.toolKind === "execute" ||
        name.includes("shell") ||
        name.includes("task") ||
        name.includes("exec") ||
        tool.status === "in_progress" ||
        tool.status === "pending";
      if (!isTask) continue;
      tasks.push({
        id: tool.id,
        title: tool.title || tool.id,
        kind: tool.toolKind || "other",
        status: tool.status,
      });
    }
    if (tasks.length > 0) {
      groups.push({
        sessionId: s.id,
        sessionTitle: s.title || s.id,
        tasks,
      });
    }
  }
  return groups;
}

export function groupDelegationsBySession(
  sessions: readonly SessionState[],
): SessionDelegationGroup[] {
  const groups: SessionDelegationGroup[] = [];
  for (const s of sessions) {
    const delegations: DelegationRow[] = [];
    for (const item of s.items) {
      if (item.kind !== "tool") continue;
      const tool = s.tools[item.id];
      if (!tool) continue;
      const name = `${tool.title} ${tool.toolKind ?? ""}`.toLowerCase();
      const input = asRecord(tool.input);
      const output = asRecord(tool.output);
      // `delegate` returns `sub_session_id` (not `sessionId`). Support both
      // legacy/camelCase responses and the canonical snake_case wire format.
      const targetSessionId =
        [output?.sub_session_id, output?.subSessionId, output?.session_id, output?.sessionId,
          input?.sub_session_id, input?.subSessionId, input?.session_id, input?.sessionId]
          .find((value): value is string => typeof value === "string" && value.length > 0);
      const prompt = typeof input?.prompt === "string" && input.prompt.trim()
        ? input.prompt.trim()
        : undefined;
      const isDelegation =
        name.includes("delegat") ||
        name.includes("subagent") ||
        name.includes("spawn");
      // `delegation_check` asks about a delegation; it does not start one.
      if (!isDelegation || name.includes("delegation_check")) continue;
      delegations.push({
        id: tool.id,
        title: tool.title || tool.id,
        status: tool.status,
        targetSessionId,
        prompt,
      });
    }
    if (delegations.length > 0) {
      groups.push({
        sessionId: s.id,
        sessionTitle: s.title || s.id,
        delegations,
      });
    }
  }
  return groups;
}

/**
 * Replaces tool-call status with the delegation's own. A `delegate` call
 * "completes" once the work has started, so without live state it is unknown.
 * Delegations whose parent transcript is not loaded get a row from the list.
 */
/**
 * The delegations found in what is loaded of each open session, together with the ones a
 * scan of the saved histories found.
 *
 * An open session may hold only the end of its history, so a scan can know calls the page
 * does not; the page in turn knows the newest calls, their prompts and their live state. For
 * a session in both, the rows are joined by call id: the scan's order (the whole history's)
 * first, the loaded row's details where both have one, then loaded rows the scan had not seen.
 */
export function mergeDelegationGroups(
  loaded: readonly SessionDelegationGroup[],
  scanned: readonly SessionDelegationGroup[],
): SessionDelegationGroup[] {
  const scannedBySession = new Map(scanned.map(group => [group.sessionId, group] as const));
  const out: SessionDelegationGroup[] = loaded.map(group => {
    const saved = scannedBySession.get(group.sessionId);
    if (!saved) return group;
    const live = new Map(group.delegations.map(row => [row.id, row] as const));
    const known = new Set(saved.delegations.map(row => row.id));
    return {
      ...group,
      delegations: [
        ...saved.delegations.map(row => live.get(row.id) ?? row),
        ...group.delegations.filter(row => !known.has(row.id)),
      ],
    };
  });
  const shown = new Set(loaded.map(group => group.sessionId));
  return [...out, ...scanned.filter(group => !shown.has(group.sessionId))];
}

export function withLiveDelegations(
  groups: readonly SessionDelegationGroup[],
  sessions: readonly SessionSummary[],
): SessionDelegationGroup[] {
  const live = new Map(sessions.flatMap(s => s.delegation ? [[s.id, s.delegation] as const] : []));
  const seen = new Set<string>();
  const out = groups.map(group => ({
    ...group,
    delegations: group.delegations.map(row => {
      const state = row.targetSessionId ? live.get(row.targetSessionId) : undefined;
      if (state) {
        seen.add(row.targetSessionId!);
        return { ...row, status: state.status, prompt: row.prompt ?? state.prompt };
      }
      return row.status === "completed" && row.title.toLowerCase().includes("delegat")
        ? { ...row, status: "unknown" }
        : row;
    }),
  }));
  for (const [id, state] of live) {
    if (seen.has(id)) continue;
    const row: DelegationRow = { id, title: "delegate", status: state.status, targetSessionId: id, prompt: state.prompt };
    const index = out.findIndex(g => g.sessionId === state.parentSessionId);
    if (index >= 0) out[index] = { ...out[index]!, delegations: [...out[index]!.delegations, row] };
    else out.push({
      sessionId: state.parentSessionId,
      sessionTitle: sessions.find(s => s.id === state.parentSessionId)?.title ?? state.parentSessionId,
      delegations: [row],
    });
  }
  return out;
}
