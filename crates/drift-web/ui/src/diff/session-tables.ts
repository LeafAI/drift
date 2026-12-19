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
      if (!isDelegation) continue;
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
