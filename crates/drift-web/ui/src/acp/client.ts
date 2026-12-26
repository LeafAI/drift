import { noAttachments, type AttachmentCapabilities, type AttachmentBlock } from "../lib/attachments";
import type { ClientToolDefinition } from "../lib/tts";
/**
 * The ACP client: the calls the UI makes, and routing of what the server sends.
 *
 * Built on `RpcConnection` and a tiny `Socket` interface, so it runs unchanged
 * against a fake socket in tests and against the browser's `WebSocket` in the
 * page.
 */

import { RpcConnection, RpcError } from "./rpc";
import {
  isRecord,
  parseCheckpoint,
  parseHistoryCursor,
  parseHistoryPosition,
  parseModes,
  parseSessionList,
  parseSessionUpdate,
  type Checkpoint,
  type HistoryCursor,
  type HistoryPosition,
  type ModeState,
  type SessionSummary,
  type SessionUpdate,
} from "./types";

/** What the client needs from a transport. */
export interface Socket {
  send(text: string): void;
  close(): void;
}

export type StopReason = "end_turn" | "max_tokens" | "max_turn_requests" | "refusal" | "cancelled" | string;

export interface ClientEvents {
  /** A parsed `session/update`. Unknown kinds are not delivered. */
  onUpdate(sessionId: string, update: SessionUpdate): void;
  onCheckpoint?(sessionId: string, checkpoint: Checkpoint): void;
  /**
   * The server asked a question that needs an answer from the user
   * (`session/request_permission`). Resolve with the ACP outcome, or reject to
   * answer with an error.
   */
  onPermissionRequest?(request: PermissionRequest): Promise<PermissionOutcome>;
  /** Client-side ACP extension tools advertised via `_meta.clientTools` on `initialize`. */
  clientTools?: readonly ClientToolDefinition[];
  /** Handler for `_`-prefixed ACP extension tool calls invoked by the server. */
  onExtToolRequest?(method: string, params: unknown): Promise<unknown>;
  onProtocolWarning?(message: string): void;
  onQueueProgress?(sessionId: string, clientId: string, status: "queued" | "started", requestId: string | null): void;
}

export interface PermissionOption {
  readonly optionId: string;
  readonly name: string;
  readonly kind: string;
}

export interface PermissionRequest {
  readonly sessionId: string;
  readonly toolCallId: string;
  readonly title: string;
  readonly toolKind: string;
  /** drift's `_meta.toolName`: `ask_user` marks a question rather than a permission. */
  readonly toolName: string;
  readonly rawInput?: unknown;
  readonly options: readonly PermissionOption[];
  /** drift's id for the approval, shared by every copy sent to the user's connections. */
  readonly approvalId: string | null;
}

export type PermissionOutcome =
  | { readonly outcome: "cancelled" }
  | { readonly outcome: "selected"; readonly optionId: string; readonly reason?: string };

export interface ThinkingLevel {
  readonly currentValue: string;
  readonly options: readonly string[];
  readonly providerDefault: string | null;
}

export function parseThinkingLevel(value: unknown): ThinkingLevel | null {
  if (!isRecord(value) || value.id !== "reasoning_effort" || typeof value.currentValue !== "string" || !Array.isArray(value.options)) return null;
  const options = value.options.filter((v): v is string => typeof v === "string");
  if (!options.includes(value.currentValue)) return null;
  return { currentValue: value.currentValue, options, providerDefault: typeof value.providerDefault === "string" ? value.providerDefault : null };
}

function responseThinkingLevel(value: unknown): ThinkingLevel | null {
  return isRecord(value) && isRecord(value._meta) ? parseThinkingLevel(value._meta.thinkingLevel) : null;
}

export interface LoadedSession {
  readonly modes: ModeState | null;
  readonly thinkingLevel?: ThinkingLevel | null;
  /** Present when the server replayed only the end of the history. */
  readonly history?: HistoryPosition;
  /** Present when the server put the messages in the response. */
  readonly messages?: LoadedMessages;
}

/** Messages of a session, and how to ask for the ones that come after them. */
export interface LoadedMessages {
  /** These follow the message that was named; otherwise they are the newest page. */
  readonly resumed: boolean;
  readonly updates: readonly SessionUpdate[];
  readonly end: HistoryCursor | null;
}

/** The part of its history a `session/load` asks for. */
export interface HistoryRequest {
  /** Replay only this many of the newest messages. */
  readonly limit: number;
  /** ...and however many more it takes to reach back to this one, which is already on screen. */
  readonly since?: HistoryCursor | null;
  /** The newest message already here: send only what came after it. Needs `supportsResume`. */
  readonly after?: HistoryCursor | null;
}

/** One page of older history, in the order it happened. */
export interface HistoryPage extends HistoryPosition {
  readonly updates: readonly SessionUpdate[];
}

const HISTORY_METHOD = "_cc.leafai/session/history";
const HISTORY_LIMIT_KEY = "cc.leafai/historyLimit";
const HISTORY_SINCE_KEY = "cc.leafai/historySince";
const HISTORY_INLINE_KEY = "cc.leafai/historyInline";
const HISTORY_AFTER_KEY = "cc.leafai/historyAfter";
const HISTORY_CHECKPOINTS_KEY = "cc.leafai/historyCheckpoints";
const CHECKPOINT_METHOD = "_cc.leafai/session/checkpoint";

export interface ConfiguredProvider {
  readonly name: string;
  readonly providerType: string;
  readonly model: string;
  readonly isDefault: boolean;
}

export interface WorkspaceEntry {
  readonly name: string;
  readonly path: string;
  readonly isDir: boolean;
  readonly size?: number;
}

export interface ListDirResult {
  readonly root: string;
  readonly path: string;
  readonly entries: readonly WorkspaceEntry[];
  readonly truncated: boolean;
}

export interface ProjectConfig {
  readonly instructions?: string;
  readonly skills?: readonly string[];
  readonly mcpServers?: readonly string[];
  readonly defaultProvider?: string;
  readonly defaultModel?: string;
}

export function parseProjectConfig(value: unknown): ProjectConfig | undefined {
  if (!isRecord(value)) return undefined;
  const toStringList = (v: unknown): string[] | undefined =>
    Array.isArray(v) ? v.filter((item): item is string => typeof item === "string") : undefined;
  const cfg: {
    instructions?: string;
    skills?: string[];
    mcpServers?: string[];
    defaultProvider?: string;
    defaultModel?: string;
  } = {};
  if (typeof value.instructions === "string") cfg.instructions = value.instructions;
  const skills = toStringList(value.skills);
  if (skills) cfg.skills = skills;
  const mcpServers = toStringList(value.mcpServers);
  if (mcpServers) cfg.mcpServers = mcpServers;
  if (typeof value.defaultProvider === "string") cfg.defaultProvider = value.defaultProvider;
  if (typeof value.defaultModel === "string") cfg.defaultModel = value.defaultModel;
  return Object.keys(cfg).length > 0 ? cfg : undefined;
}

export interface ProjectRecord {
  readonly id: string;
  readonly owner?: string;
  readonly canonicalDir: string;
  readonly name: string;
  readonly description: string;
  readonly createdAt: string;
  readonly updatedAt: string;
  readonly archived: boolean;
  readonly archivedAt?: string;
  readonly revision: number;
  readonly config?: ProjectConfig;
}

export function parseProjectRecord(value: unknown): ProjectRecord {
  if (
    !isRecord(value) ||
    typeof value.id !== "string" ||
    typeof value.canonicalDir !== "string" ||
    typeof value.name !== "string" ||
    typeof value.createdAt !== "string" ||
    typeof value.updatedAt !== "string"
  ) {
    throw new Error("malformed project record");
  }
  return {
    id: value.id,
    ...(typeof value.owner === "string" ? { owner: value.owner } : {}),
    canonicalDir: value.canonicalDir,
    name: value.name,
    description: typeof value.description === "string" ? value.description : "",
    createdAt: value.createdAt,
    updatedAt: value.updatedAt,
    archived: value.archived === true,
    ...(typeof value.archivedAt === "string" ? { archivedAt: value.archivedAt } : {}),
    revision:
      typeof value.revision === "number" && Number.isInteger(value.revision) && value.revision >= 1
        ? value.revision
        : 1,
    ...(parseProjectConfig(value.config) ? { config: parseProjectConfig(value.config) } : {}),
  };
}

export interface DiscoveredProjectCandidate {
  readonly canonicalDir: string;
  readonly suggestedName: string;
  readonly sessionCount: number;
  readonly alreadyRegistered: boolean;
  readonly projectId?: string;
}

export interface SkippedProjectCandidate {
  readonly directory: string;
  readonly reason: string;
  readonly sessionCount: number;
}

export interface DiscoverProjectsResult {
  readonly candidates: readonly DiscoveredProjectCandidate[];
  readonly skipped: readonly SkippedProjectCandidate[];
}

export interface ImportedProjectItem {
  readonly project: ProjectRecord;
  readonly created: boolean;
  readonly associatedSessions: number;
}

export interface ImportProjectsResult {
  readonly imported: readonly ImportedProjectItem[];
  readonly skipped: readonly SkippedProjectCandidate[];
}

function parseSkippedCandidate(value: unknown): SkippedProjectCandidate {
  if (
    !isRecord(value) ||
    typeof value.directory !== "string" ||
    typeof value.reason !== "string" ||
    typeof value.sessionCount !== "number"
  ) {
    throw new Error("malformed skipped project entry");
  }
  return {
    directory: value.directory,
    reason: value.reason,
    sessionCount: value.sessionCount,
  };
}

export function parseDiscoverProjectsResult(value: unknown): DiscoverProjectsResult {
  if (!isRecord(value) || !Array.isArray(value.candidates) || !Array.isArray(value.skipped)) {
    throw new Error("malformed _cc.leafai/project/discover response");
  }
  const candidates = value.candidates.map((item): DiscoveredProjectCandidate => {
    if (
      !isRecord(item) ||
      typeof item.canonicalDir !== "string" ||
      typeof item.suggestedName !== "string" ||
      typeof item.sessionCount !== "number" ||
      typeof item.alreadyRegistered !== "boolean"
    ) {
      throw new Error("malformed _cc.leafai/project/discover candidate");
    }
    return {
      canonicalDir: item.canonicalDir,
      suggestedName: item.suggestedName,
      sessionCount: item.sessionCount,
      alreadyRegistered: item.alreadyRegistered,
      ...(typeof item.projectId === "string" ? { projectId: item.projectId } : {}),
    };
  });
  return {
    candidates,
    skipped: value.skipped.map(parseSkippedCandidate),
  };
}

export function parseImportProjectsResult(value: unknown): ImportProjectsResult {
  if (!isRecord(value) || !Array.isArray(value.imported) || !Array.isArray(value.skipped)) {
    throw new Error("malformed _cc.leafai/project/import response");
  }
  const imported = value.imported.map((item): ImportedProjectItem => {
    if (
      !isRecord(item) ||
      typeof item.created !== "boolean" ||
      typeof item.associatedSessions !== "number"
    ) {
      throw new Error("malformed _cc.leafai/project/import entry");
    }
    return {
      project: parseProjectRecord(item.project),
      created: item.created,
      associatedSessions: item.associatedSessions,
    };
  });
  return {
    imported,
    skipped: value.skipped.map(parseSkippedCandidate),
  };
}

export interface ProjectDirResult {
  readonly root: string;
  readonly path: string;
  readonly entries: readonly { name: string; path: string }[];
  readonly truncated: boolean;
}

export function parseProjectDirResult(value: unknown): ProjectDirResult {
  if (!isRecord(value) || typeof value.root !== "string" || typeof value.path !== "string" || !Array.isArray(value.entries))
    throw new Error("malformed _cc.leafai/workspace/project_dirs response");
  const entries = value.entries.flatMap((e): ProjectDirResult["entries"][number][] =>
    isRecord(e) && typeof e.name === "string" && typeof e.path === "string" ? [{name:e.name,path:e.path}] : []);
  return { root: value.root, path: value.path, entries, truncated: value.truncated === true };
}

export interface ReadFileResult {
  readonly path: string;
  readonly binary: boolean;
  readonly truncated: boolean;
  readonly size: number;
  readonly content: string | null;
  readonly mimeType?: string;
  readonly encoding?: "utf8" | "base64";
}

export interface WorkspaceInventory {
  readonly scope: "project" | "host";
  readonly warnings: readonly string[];
  readonly skills: readonly { name: string; source: string }[];
  readonly mcpServers: readonly { name: string; scope: string; transport: string; enabled: boolean; toolNames: readonly string[]; description?: string }[];
  readonly peers: readonly { agentKey: string; description: string; address: string; port: number; tls: boolean; auth: string; connected: boolean; lastUsed: string; attachedSessions: readonly string[] }[];
}

/** Strictly accept display-safe metadata; never expose arbitrary RPC properties. */
export function parseWorkspaceInventory(value: unknown): WorkspaceInventory {
  if (!isRecord(value) || !Array.isArray(value.skills) || !Array.isArray(value.mcpServers) || !Array.isArray(value.peers))
    throw new Error("malformed _cc.leafai/workspace/inventory response");
  const skills = value.skills.flatMap((v): WorkspaceInventory["skills"][number][] =>
    isRecord(v) && typeof v.name === "string" && typeof v.source === "string" ? [{ name: v.name, source: v.source }] : []);
  const mcpServers = value.mcpServers.flatMap((v): WorkspaceInventory["mcpServers"][number][] =>
    isRecord(v) && typeof v.name === "string" && Array.isArray(v.toolNames) ? [{
      name: v.name, scope: typeof v.scope === "string" ? v.scope : "unknown",
      transport: typeof v.transport === "string" ? v.transport : "unknown", enabled: v.enabled === true,
      toolNames: v.toolNames.filter((n): n is string => typeof n === "string"),
      ...(typeof v.description === "string" ? { description: v.description } : {}),
    }] : []);
  const peers = value.peers.flatMap((v): WorkspaceInventory["peers"][number][] =>
    isRecord(v) && typeof v.agent_key === "string" && typeof v.address === "string" ? [{
      agentKey: v.agent_key,
      description: typeof v.description === "string" ? v.description : v.agent_key,
      address: v.address, port: typeof v.port === "number" ? v.port : 0,
      tls: v.tls === true, auth: typeof v.auth === "string" ? v.auth : "unknown",
      connected: v.connected === true, lastUsed: typeof v.last_used === "string" ? v.last_used : "",
      attachedSessions: Array.isArray(v.attached_sessions) ? v.attached_sessions.filter((id): id is string => typeof id === "string") : [],
    }] : []);
  const warnings = Array.isArray(value.warnings) ? value.warnings.filter((w): w is string => typeof w === "string") : [];
  return { scope: value.scope === "host" ? "host" : "project", warnings, skills, mcpServers, peers };
}

export interface ScheduledTimer {
  readonly id: string;
  readonly reason: string;
  readonly recurring: boolean;
  readonly status: string;
  readonly nextRunAt: string | null;
  readonly intervalSeconds: number | null;
}

export interface PlanItem {
  readonly id: string;
  readonly order: number;
  readonly content: string;
  readonly status: string;
}

export interface ActiveProviderInfo {
  readonly providerName?: string | null;
  readonly providerType?: string;
  readonly model: string;
  readonly overridden: boolean;
  readonly thinkingLevel?: ThinkingLevel | null;
}

export interface ProviderListResult {
  readonly providers: readonly ConfiguredProvider[];
  readonly defaultProvider: string | null;
  readonly defaultModel: string;
  readonly active: ActiveProviderInfo;
}

export type ProviderSetInput =
  | {
      readonly sessionId: string;
      readonly providerName: string;
      readonly model?: string;
    }
  | {
      readonly sessionId: string;
      readonly providerType: string;
      readonly model: string;
      readonly apiKey: string;
      readonly authType?: "api-key" | "bearer";
      readonly baseUrl?: string;
    };

function parseUpdates(sessionId: string, raw: readonly unknown[]): SessionUpdate[] {
  return raw.flatMap((update) => {
    const parsed = parseSessionUpdate({ sessionId, update });
    return parsed ? [parsed.update] : [];
  });
}

export class AcpClient {
  private readonly rpc: RpcConnection;
  supportsQueuePromotion = false;
  supportsQueueDequeue = false;
  /** The server can replay just the end of a session and page back through the rest. */
  supportsHistoryPaging = false;
  /** The server can send what came after a message, and says which message we have reached. */
  supportsResume = false;
  attachmentCapabilities: AttachmentCapabilities = noAttachments;

  constructor(
    socket: Socket,
    private readonly events: ClientEvents,
  ) {
    this.rpc = new RpcConnection((t) => socket.send(t), {
      onNotification: (method, params) => this.onNotification(method, params),
      onRequest: (method, params) => this.onRequest(method, params),
      onMalformed: (_text, why) => this.events.onProtocolWarning?.(`ignored a malformed frame: ${why}`),
    });
  }

  /** Feed a received text frame. */
  receive(text: string): void {
    this.rpc.receive(text);
  }

  /** The transport closed. */
  closed(reason: Error): void {
    this.rpc.close(reason);
  }

  get isClosed(): boolean {
    return this.rpc.isClosed;
  }

  async initialize(): Promise<void> {
    const hasTools = this.events.clientTools && this.events.clientTools.length > 0;
    const response = await this.rpc.request("initialize", {
      protocolVersion: 1,
      clientCapabilities: {},
      _meta: { [HISTORY_CHECKPOINTS_KEY]: true, ...(hasTools && { clientTools: this.events.clientTools }) },
    });
    const capabilities = isRecord(response) && isRecord(response.agentCapabilities) ? response.agentCapabilities : {};
    const meta = isRecord(capabilities._meta) ? capabilities._meta : {};
    const queue = meta["cc.leafai/sessionQueue"];
    this.supportsQueuePromotion = isRecord(queue) && queue.promote === "_cc.leafai/session/promote" && queue.progress === "_cc.leafai/session/queueProgress";
    this.supportsQueueDequeue = isRecord(queue) && queue.dequeue === "_cc.leafai/session/dequeue" && queue.progress === "_cc.leafai/session/queueProgress";
    const history = meta["cc.leafai/sessionHistory"];
    this.supportsHistoryPaging = isRecord(history) && history.page === HISTORY_METHOD && history.limit === HISTORY_LIMIT_KEY;
    this.supportsResume = this.supportsHistoryPaging && isRecord(history) && history.inline === HISTORY_INLINE_KEY
      && history.after === HISTORY_AFTER_KEY && history.checkpoints === HISTORY_CHECKPOINTS_KEY;
    const prompt = isRecord(capabilities.promptCapabilities) ? capabilities.promptCapabilities : {};
    this.attachmentCapabilities = { image: prompt.image === true, embeddedContext: prompt.embeddedContext === true };
  }

  async delegationHistory(ids: string[]) {
    const result = await this.rpc.request("session/list", {
      _meta: { "cc.leafai/sessionPoll": true, "cc.leafai/delegationHistory": ids },
    });
    if (!isRecord(result) || !Array.isArray(result.sessions)) throw new Error("History unavailable");
    const groups: import("../diff/session-tables").SessionDelegationGroup[] = [];
    let scanned = 0;
    for (const item of result.sessions) {
      if (!isRecord(item) || typeof item.sessionId !== "string" || !ids.includes(item.sessionId)
        || !isRecord(item._meta) || !Array.isArray(item._meta.delegations)) continue;
      scanned++;
      const delegations = item._meta.delegations.flatMap(row =>
        isRecord(row) && typeof row.id === "string" && typeof row.title === "string" && typeof row.status === "string"
          ? [{ id: row.id, title: row.title, status: row.status,
            targetSessionId: typeof row.targetSessionId === "string" ? row.targetSessionId : undefined }] : []);
      if (delegations.length) groups.push({ sessionId: item.sessionId,
        sessionTitle: typeof item.title === "string" ? item.title : item.sessionId, delegations });
    }
    return { groups, scanned };
  }

  async listSessions(): Promise<SessionSummary[]> {
    return parseSessionList(await this.rpc.request("session/list", { _meta: { "cc.leafai/sessionPoll": true } }));
  }

  async newSession(cwd: string, projectId?: string): Promise<{ id: string; modes: ModeState | null; thinkingLevel?: ThinkingLevel | null }> {
    const params = projectId
      ? { cwd, mcpServers: [], _meta: { projectId } }
      : { cwd, mcpServers: [] };
    const r = await this.rpc.request("session/new", params);
    if (!isRecord(r) || typeof r.sessionId !== "string") throw new Error("the server did not return a session id");
    return { id: r.sessionId, modes: parseModes(r.modes), ...(responseThinkingLevel(r) ? {thinkingLevel: responseThinkingLevel(r)} : {}) };
  }

  /**
   * History normally arrives after the response. When reconnecting during
   * a live stream, request an explicit replay boundary before live updates.
   */
  async loadSession(id: string, cwd: string, activeOnly = false, replayFirst = false, history?: HistoryRequest): Promise<LoadedSession> {
    // A server that does not page would ignore the limit and replay everything,
    // which is still correct; the keys are sent only where they mean something.
    const paged = history && this.supportsHistoryPaging ? history : undefined;
    const r = await this.rpc.request("session/load", {
      sessionId: id, cwd, mcpServers: [],
      ...((activeOnly || replayFirst || paged) && { _meta: {
        ...(activeOnly && { "cc.leafai/activeOnly": true }),
        ...(replayFirst && { "cc.leafai/replayBeforeResponse": true }),
        ...(paged && { [HISTORY_LIMIT_KEY]: paged.limit }),
        ...(paged?.since && !this.supportsResume && { [HISTORY_SINCE_KEY]: paged.since }),
        ...(paged && this.supportsResume && { [HISTORY_INLINE_KEY]: true }),
        ...(paged?.after && this.supportsResume && { [HISTORY_AFTER_KEY]: paged.after }),
      } }),
    });
    const raw = isRecord(r) && isRecord(r._meta) ? r._meta.history : null;
    const position = parseHistoryPosition(raw);
    const messages: LoadedMessages | null = isRecord(raw) && Array.isArray(raw.updates)
      ? { resumed: raw.resumed === true, updates: parseUpdates(id, raw.updates), end: parseHistoryCursor(raw.end) } : null;
    return {
      modes: isRecord(r) ? parseModes(r.modes) : null,
      ...(responseThinkingLevel(r) ? {thinkingLevel: responseThinkingLevel(r)} : {}),
      ...(position && { history: position }),
      ...(messages && { messages }),
    };
  }

  /** The page of `sessionId`'s history just before the message `before` names. */
  async sessionHistory(sessionId: string, before: HistoryCursor, limit: number): Promise<HistoryPage> {
    const r = await this.rpc.request(HISTORY_METHOD, { sessionId, before, limit });
    const position = parseHistoryPosition(r);
    if (!isRecord(r) || !position || !Array.isArray(r.updates)) throw new Error("malformed session history response");
    return { ...position, updates: parseUpdates(sessionId, r.updates) };
  }

  /** Sends a prompt and resolves when the turn ends. */
  async prompt(sessionId: string, text: string, immediate = false, clientId?: string, attachments: readonly AttachmentBlock[] = []): Promise<StopReason> {
    const r = await this.rpc.request("session/prompt", {
      sessionId, prompt: [{ type: "text", text }, ...attachments],
      _meta: {
        "cc.leafai/keepRunning": true,
        ...(clientId !== undefined ? { "cc.leafai/queueRequest": clientId } : immediate ? { "cc.leafai/insert": true } : {}),
      },
    });
    return isRecord(r) && typeof r.stopReason === "string" ? r.stopReason : "end_turn";
  }

  async promotePrompt(sessionId: string, requestId: string): Promise<boolean> {
    const result = await this.rpc.request("_cc.leafai/session/promote", { sessionId, request_id: requestId });
    return isRecord(result) && result.promoted === true;
  }

  async dequeuePrompt(sessionId: string, requestId: string): Promise<boolean> {
    const result = await this.rpc.request("_cc.leafai/session/dequeue", { sessionId, request_id: requestId });
    return isRecord(result) && result.removed === true;
  }

  cancel(sessionId: string): void {
    this.rpc.notify("session/cancel", { sessionId });
  }

  async setThinkingLevel(sessionId: string, value: string): Promise<ThinkingLevel> {
    const result = await this.rpc.request("session/set_config_option", { sessionId, configId: "reasoning_effort", value });
    const level = responseThinkingLevel(result);
    if (!level) throw new Error("Server did not acknowledge thinking level");
    return level;
  }

  async setMode(sessionId: string, modeId: string): Promise<void> {
    await this.rpc.request("session/set_mode", { sessionId, modeId });
  }

  async listProviders(sessionId?: string): Promise<ProviderListResult> {
    const r = await this.rpc.request("_cc.leafai/provider/list", sessionId ? { sessionId } : {});
    if (!isRecord(r)) throw new Error("malformed _cc.leafai/provider/list response");
    const rawList = Array.isArray(r.providers) ? r.providers : [];
    const providers: ConfiguredProvider[] = [];
    for (const p of rawList) {
      if (!isRecord(p) || typeof p.name !== "string") continue;
      providers.push({
        name: p.name,
        providerType: typeof p.providerType === "string" ? p.providerType : p.name,
        model: typeof p.model === "string" ? p.model : "",
        isDefault: p.isDefault === true,
      });
    }
    const rawActive = isRecord(r.active) ? r.active : {};
    return {
      providers,
      defaultProvider: typeof r.defaultProvider === "string" ? r.defaultProvider : null,
      defaultModel: typeof r.defaultModel === "string" ? r.defaultModel : "",
      active: {
        providerName: typeof rawActive.providerName === "string" ? rawActive.providerName : null,
        providerType: typeof rawActive.providerType === "string" ? rawActive.providerType : undefined,
        model: typeof rawActive.model === "string" ? rawActive.model : "",
        overridden: rawActive.overridden === true,
        ...(parseThinkingLevel(rawActive.thinkingLevel) ? { thinkingLevel: parseThinkingLevel(rawActive.thinkingLevel) } : {}),
      },
    };
  }

  async setProvider(params: ProviderSetInput): Promise<{ providerType: string; model: string }> {
    const r = await this.rpc.request("_cc.leafai/provider/set", params);
    if (!isRecord(r)) return { providerType: "", model: "" };
    return {
      providerType: typeof r.providerType === "string" ? r.providerType : "",
      model: typeof r.model === "string" ? r.model : "",
    };
  }

  async deleteSession(sessionId: string): Promise<void> {
    await this.rpc.request("session/delete", { sessionId });
  }

  async closeSession(sessionId: string): Promise<void> {
    await this.rpc.request("session/close", { sessionId });
  }

  async listProjects(includeArchived = false): Promise<ProjectRecord[]> {
    const response = await this.rpc.request("_cc.leafai/project/list", { includeArchived });
    if (!isRecord(response) || !Array.isArray(response.projects)) {
      throw new Error("malformed _cc.leafai/project/list response");
    }
    return response.projects.map(parseProjectRecord);
  }

  async getProject(id: string): Promise<ProjectRecord> {
    const response = await this.rpc.request("_cc.leafai/project/get", { id });
    if (!isRecord(response)) throw new Error("malformed _cc.leafai/project/get response");
    return parseProjectRecord(response.project);
  }

  async createProject(input: {
    directory: string;
    name?: string;
    description?: string;
  }): Promise<ProjectRecord> {
    const response = await this.rpc.request("_cc.leafai/project/create", input);
    if (!isRecord(response)) throw new Error("malformed _cc.leafai/project/create response");
    return parseProjectRecord(response.project);
  }

  async updateProject(
    id: string,
    patch: {
      name?: string;
      description?: string;
      archived?: boolean;
      expectedRevision?: number;
      config?: ProjectConfig;
    },
  ): Promise<ProjectRecord> {
    const response = await this.rpc.request("_cc.leafai/project/update", { id, ...patch });
    if (!isRecord(response)) throw new Error("malformed _cc.leafai/project/update response");
    return parseProjectRecord(response.project);
  }

  async discoverProjects(): Promise<DiscoverProjectsResult> {
    const response = await this.rpc.request("_cc.leafai/project/discover", {});
    return parseDiscoverProjectsResult(response);
  }

  async importProjects(directories: string[]): Promise<ImportProjectsResult> {
    const response = await this.rpc.request("_cc.leafai/project/import", { directories });
    return parseImportProjectsResult(response);
  }

  async createProjectDir(sessionId: string | null, path: string, name: string): Promise<{root:string;path:string}> {
    const response = await this.rpc.request("_cc.leafai/workspace/project_mkdir", {
      ...(sessionId ? { sessionId } : {}), path, name,
    });
    if (!isRecord(response) || typeof response.root !== "string" || typeof response.path !== "string")
      throw new Error("malformed _cc.leafai/workspace/project_mkdir response");
    return { root: response.root, path: response.path };
  }

  async listProjectDirs(sessionId: string | null, path = ""): Promise<ProjectDirResult> {
    const params = { ...(sessionId ? { sessionId } : {}), path };
    return parseProjectDirResult(await this.rpc.request("_cc.leafai/workspace/project_dirs", params));
  }

  async listDir(sessionId: string, path = ""): Promise<ListDirResult> {
    const r = await this.rpc.request("_cc.leafai/workspace/list_dir", { sessionId, path });
    if (!isRecord(r)) throw new Error("malformed _cc.leafai/workspace/list_dir response");
    const rawEntries = Array.isArray(r.entries) ? r.entries : [];
    const entries: WorkspaceEntry[] = [];
    for (const e of rawEntries) {
      if (!isRecord(e) || typeof e.name !== "string" || typeof e.path !== "string") continue;
      entries.push({
        name: e.name,
        path: e.path,
        isDir: e.isDir === true,
        ...(typeof e.size === "number" ? { size: e.size } : {}),
      });
    }
    return {
      root: typeof r.root === "string" ? r.root : "",
      path: typeof r.path === "string" ? r.path : "",
      entries,
      truncated: r.truncated === true,
    };
  }

  async readFile(sessionId: string, path: string): Promise<ReadFileResult> {
    const r = await this.rpc.request("_cc.leafai/workspace/read_file", { sessionId, path });
    if (!isRecord(r)) throw new Error("malformed _cc.leafai/workspace/read_file response");
    const mimeType = typeof r.mimeType === "string" ? r.mimeType : undefined;
    const encoding = r.encoding === "base64" || r.encoding === "utf8" ? r.encoding : undefined;
    return {
      path: typeof r.path === "string" ? r.path : path,
      binary: r.binary === true,
      truncated: r.truncated === true,
      size: typeof r.size === "number" ? r.size : 0,
      content: typeof r.content === "string" ? r.content : null,
      ...(mimeType ? { mimeType } : {}),
      ...(encoding ? { encoding } : {}),
    };
  }

  async getWorkspaceInventory(sessionId?: string | null): Promise<WorkspaceInventory> {
    const params = sessionId ? { sessionId } : {};
    return parseWorkspaceInventory(await this.rpc.request("_cc.leafai/workspace/inventory", params));
  }

  async getScheduler(sessionId: string): Promise<ScheduledTimer[]> {
    const result = await this.rpc.request("_cc.leafai/session/scheduler", { sessionId });
    if (!isRecord(result) || !Array.isArray(result.timers)) throw new Error("malformed _cc.leafai/session/scheduler response");
    return result.timers.flatMap((item): ScheduledTimer[] => {
      if (!isRecord(item) || typeof item.id !== "string" || typeof item.reason !== "string") return [];
      return [{
        id: item.id,
        reason: item.reason,
        recurring: item.recurring === true,
        status: typeof item.status === "string" ? item.status : "unknown",
        nextRunAt: typeof item.nextRunAt === "string" ? item.nextRunAt : null,
        intervalSeconds: typeof item.intervalSeconds === "number" ? item.intervalSeconds : null,
      }];
    });
  }

  async listWorkspaceSchedules(limit = 100): Promise<unknown[]> {
    const r = await this.rpc.request("_cc.leafai/workspace/schedule_list", { limit });
    if (!isRecord(r) || !Array.isArray(r.items)) throw new Error("malformed _cc.leafai/workspace/schedule_list response");
    return r.items;
  }

  async createWorkspaceSchedule(input: {
    name: string;
    targetMode: string;
    targetSessionId?: string | null;
    projectId?: string | null;
    kind: string;
    expression: string;
    timezone: string;
    nextRunAt?: string | null;
    misfirePolicy?: string;
  }): Promise<unknown> {
    return this.rpc.request("_cc.leafai/workspace/schedule_create", input);
  }

  async updateWorkspaceSchedule(input: {
    id: string;
    expectedRevision?: number;
    name?: string;
    expression?: string;
    timezone?: string;
    status?: "running" | "paused" | "cancelled";
    nextRunAt?: string | null;
    lastRunAt?: string | null;
    misfirePolicy?: "fire_once" | "skip" | "catch_up";
  }): Promise<unknown> {
    return this.rpc.request("_cc.leafai/workspace/schedule_update", input);
  }

  async triggerWorkspaceSchedule(scheduleId: string, occurrenceKey: string): Promise<unknown> {
    return this.rpc.request("_cc.leafai/workspace/schedule_trigger", { scheduleId, occurrenceKey });
  }

  async listWorkspaceScheduleRuns(scheduleId?: string, limit = 100): Promise<unknown[]> {
    const params: Record<string, unknown> = { limit };
    if (scheduleId) params.scheduleId = scheduleId;
    const r = await this.rpc.request("_cc.leafai/workspace/schedule_runs_list", params);
    if (!isRecord(r) || !Array.isArray(r.items)) throw new Error("malformed _cc.leafai/workspace/schedule_runs_list response");
    return r.items;
  }

  async recoverWorkspaceScheduleRuns(): Promise<{ recoveredUnknown: number }> {
    const r = await this.rpc.request("_cc.leafai/workspace/schedule_recover", {});
    if (!isRecord(r) || typeof r.recoveredUnknown !== "number") {
      throw new Error("malformed _cc.leafai/workspace/schedule_recover response");
    }
    return { recoveredUnknown: r.recoveredUnknown };
  }

  async listWorkspaceDelegations(filter?: {
    parentSessionId?: string;
    status?: string;
    limit?: number;
  }): Promise<unknown[]> {
    const r = await this.rpc.request("_cc.leafai/workspace/delegation_list", filter ?? {});
    if (!isRecord(r) || !Array.isArray(r.items)) throw new Error("malformed _cc.leafai/workspace/delegation_list response");
    return r.items;
  }

  async createWorkspaceDelegation(input: {
    requestId: string;
    parentSessionId: string;
    targetSessionId?: string | null;
    projectId?: string | null;
    summary?: string | null;
  }): Promise<unknown> {
    return this.rpc.request("_cc.leafai/workspace/delegation_create", input);
  }

  async updateWorkspaceDelegationStatus(input: {
    id: string;
    status: "queued" | "running" | "completed" | "failed" | "cancelled" | "unknown";
    targetSessionId?: string | null;
    summary?: string | null;
  }): Promise<unknown> {
    return this.rpc.request("_cc.leafai/workspace/delegation_update_status", input);
  }

  async retryWorkspaceDelegation(id: string, requestId: string): Promise<unknown> {
    return this.rpc.request("_cc.leafai/workspace/delegation_retry", { id, requestId });
  }

  async getPlan(sessionId: string): Promise<PlanItem[]> {
    const r = await this.rpc.request("_cc.leafai/session/plan", { sessionId });
    if (!isRecord(r)) throw new Error("malformed _cc.leafai/session/plan response");
    const rawItems = Array.isArray(r.items) ? r.items : [];
    const items: PlanItem[] = [];
    for (const item of rawItems) {
      if (!isRecord(item)) continue;
      const content = typeof item.content === "string" ? item.content : "";
      const status = typeof item.status === "string" ? item.status : "open";
      const id =
        typeof item.id === "number"
          ? String(item.id)
          : typeof item.id === "string" && item.id.length > 0
            ? item.id
            : String(items.length + 1);
      const order = typeof item.order === "number" ? item.order : items.length + 1;
      if (content.length > 0) {
        items.push({ id, order, content, status });
      }
    }
    items.sort((a, b) => a.order - b.order || Number(a.id) - Number(b.id));
    return items;
  }

  // ---- inbound -----------------------------------------------------------------

  private onNotification(method: string, params: unknown): void {
    if (method === "_cc.leafai/session/queueProgress" && isRecord(params)) {
      const { sessionId, client_id, request_id, status } = params;
      if (typeof sessionId === "string" && typeof client_id === "string" &&
          (status === "started" || (status === "queued" && typeof request_id === "string"))) {
        this.events.onQueueProgress?.(sessionId, client_id, status, typeof request_id === "string" ? request_id : null);
      }
      return;
    }
    if (method === CHECKPOINT_METHOD) {
      const parsed = parseCheckpoint(params);
      if (parsed) this.events.onCheckpoint?.(parsed.sessionId, parsed.checkpoint);
      return;
    }
    if (method !== "session/update") return; // unknown notifications are ignored
    const parsed = parseSessionUpdate(params);
    if (parsed) this.events.onUpdate(parsed.sessionId, parsed.update);
  }

  private async onRequest(method: string, params: unknown): Promise<unknown> {
    if (method.startsWith("_") && this.events.onExtToolRequest) {
      return this.events.onExtToolRequest(method, params);
    }
    if (method !== "session/request_permission" || !this.events.onPermissionRequest) {
      throw new RpcError(-32601, `method not found: ${method}`);
    }
    const request = parsePermissionRequest(params);
    if (!request) throw new RpcError(-32602, "malformed session/request_permission");
    const outcome = await this.events.onPermissionRequest(request);
    return outcome.outcome === "cancelled"
      ? { outcome: { outcome: "cancelled" } }
      : {
          outcome: { outcome: "selected", optionId: outcome.optionId },
          // drift reads a typed reason from `_meta.prompt` on the response.
          ...(outcome.reason?.trim() ? { _meta: { prompt: outcome.reason.trim() } } : {}),
        };
  }
}

export function parsePermissionRequest(params: unknown): PermissionRequest | null {
  if (!isRecord(params) || typeof params.sessionId !== "string" || !isRecord(params.toolCall)) return null;
  const call = params.toolCall;
  const options: PermissionOption[] = [];
  if (Array.isArray(params.options)) {
    for (const o of params.options) {
      if (!isRecord(o) || typeof o.optionId !== "string") continue;
      options.push({
        optionId: o.optionId,
        name: typeof o.name === "string" ? o.name : o.optionId,
        kind: typeof o.kind === "string" ? o.kind : "allow_once",
      });
    }
  }
  if (options.length === 0) return null;
  const approvalId = isRecord(params._meta) && typeof params._meta.approvalId === "string" ? params._meta.approvalId : null;
  return {
    sessionId: params.sessionId,
    toolCallId: typeof call.toolCallId === "string" ? call.toolCallId : "",
    title: typeof call.title === "string" ? call.title : "Permission requested",
    toolKind: typeof call.kind === "string" ? call.kind : "other",
    toolName: isRecord(call._meta) && typeof call._meta.toolName === "string" ? call._meta.toolName : "",
    rawInput: call.rawInput,
    options,
    approvalId,
  };
}
