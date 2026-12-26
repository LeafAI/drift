import { attachmentSummary, noAttachments, type Attachment, type AttachmentCapabilities } from "../lib/attachments";
import { SPEAK_TOOL_NAME, SPEAK_TOOL_SCHEMA, isSpeechSupported, loadSpeechEnabled, speakText, stopSpeech, unlockSpeech } from "../lib/tts";
/**
 * Ties the socket, the ACP client and the state together.
 *
 * Everything with a side effect that the UI needs -- connecting, loading a
 * session, sending a prompt, stopping one -- lives here, behind a small set of
 * methods, so the components stay declarative and this can be tested against a
 * fake socket and a fake clock.
 */

import { AcpClient, type ListDirResult, type PermissionRequest, type PlanItem, type PermissionOutcome, type ProviderListResult, type ProviderSetInput, type ReadFileResult } from "../acp/client";
import type { AuthApi, LoginResult, Probe } from "../auth/api";
import { settledText } from "../approval/model";
import type { OpenSocket } from "../acp/socket";
import { RpcError } from "../acp/rpc";
import { isRecord, type Checkpoint, type PermissionResolved, type SessionUpdate } from "../acp/types";
import { endpointFor, type Endpoint, type Location } from "../lib/connection-url";
import {
  activateSession, addQueuedPrompt, queueProgress, removeQueuedPrompt, setPromoting, setRemoving, addLocalUserMessage, applyToSession, beginReplay, closeTab, emptyApp, endReplay,
  prependHistory, setHistory, setHistoryLoading, catchUp, lostTrack, reachCheckpoint,
  openSession, removeSession, setBusy, setModes, setThinkingLevel, setSessionList, type AppState,
} from "./model";
import { createStore, type Store } from "./store";
import { t } from "../strings";

export type ConnectionStatus =
  | { readonly kind: "connecting" }
  | { readonly kind: "connected" }
  /** Between attempts; `attempt` counts consecutive failures. */
  | { readonly kind: "reconnecting"; readonly attempt: number }
  /**
   * The server refused us and login is not enabled there, so the likely cause is a
   * missing or wrong access token. Reconnecting would only be refused again.
   */
  | { readonly kind: "unauthorized" }
  /** The server wants a sign-in; `reason` says how we got here. */
  | { readonly kind: "login_required"; readonly reason: LoginReason }
  | { readonly kind: "failed"; readonly message: string };

/** Why the sign-in form is showing. */
export type LoginReason = "refused" | "session_ended" | "signed_out";

export interface PendingApproval {
  readonly request: PermissionRequest;
  readonly received: number;
}

/** A short message about something that happened elsewhere, shown for a few seconds. */
export interface Notice {
  readonly id: number;
  readonly text: string;
  readonly tone: "info" | "warn";
}

export type NewProviderInput =
  | { readonly providerName: string; readonly model?: string }
  | {
      readonly providerType: string;
      readonly model: string;
      readonly apiKey: string;
      readonly authType?: "api-key" | "bearer";
      readonly baseUrl?: string;
    };

export interface SessionProviderDisplay {
  readonly label: string;
  readonly model: string;
}

export interface UiState {
  readonly app: AppState;
  readonly attachmentCapabilities?: AttachmentCapabilities;
  /** Whether this server uses passwords: shows "Sign out". `null` until known. */
  readonly loginEnabled: boolean | null;
  readonly status: ConnectionStatus;
  readonly error: string | null;
  /** Approvals waiting for the user, oldest first. */
  readonly approvals: readonly PendingApproval[];
  readonly notices: readonly Notice[];
  readonly providers: ProviderListResult | null;
  readonly sessionProviders: Readonly<Record<string, SessionProviderDisplay>>;
}

export interface Clock {
  now(): number;
  setTimeout(fn: () => void, ms: number): unknown;
  clearTimeout(handle: unknown): void;
}

export interface ControllerOptions {
  readonly location: Location;
  readonly token: string | null;
  readonly openSocket: OpenSocket;
  readonly clock?: Clock;
  /**
   * The login endpoints. Absent means "this page cannot sign in", so a refused
   * connection is treated as a token problem.
   */
  readonly auth?: AuthApi;
  /** Default project directory for non-browser clients and tests. The Web UI selects explicitly. */
  readonly cwd?: string;
}

/** WebSocket close code drift uses when a login session ends (Policy). */
export const CLOSE_SESSION_ENDED = 1008;
const REPLAY_QUIET_MS = 250;
/**
 * How many messages of a session are loaded when it is opened, and per page
 * when scrolling back. Opening a long session used to replay all of it, and
 * every open session waited for the ones before it.
 */
export const HISTORY_PAGE = 32;
/** The page size when the whole history is wanted (the Changes panel's "load all"). */
const HISTORY_BULK_PAGE = 500;
const NOTICE_MS = 8000;
/** How many of our own answers to remember, to tell the user if another device's won. */
const MAX_REMEMBERED_ANSWERS = 50;
const BACKOFF_MS = [500, 1000, 2000, 4000, 8000, 15000];

const realClock: Clock = {
  now: () => Date.now(),
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (h) => clearTimeout(h as ReturnType<typeof setTimeout>),
};

/** Whether an error says the message a history cursor names is no longer in the session. */
function cursorIsGone(e: unknown): boolean {
  return e instanceof RpcError && isRecord(e.data) && e.data.reason === "cursor_not_found";
}

export class Controller {
  readonly store: Store<UiState>;
  private client: AcpClient | null = null;
  private speechEnabled = loadSpeechEnabled();
  private readonly endpoint: Endpoint;
  private readonly clock: Clock;
  private attempt = 0;
  private reconnectTimer: unknown = null;
  private replayTimers = new Map<string, unknown>();
  private promptCounts = new Map<string, number>();
  private nextPromptId = 0;
  private disposed = false;
  private generation = 0;
  private resolvers = new Map<string, (outcome: PermissionOutcome) => void>();
  /** What we answered, by approval id, so a different winner can be reported. */
  private answered = new Map<string, { optionId: string; label: string; names: ReadonlyMap<string, string> }>();
  private noticeSeq = 0;
  private pollTimer: unknown = null;
  private static readonly SESSION_POLL_MS = 10_000;
  private listRequest: Promise<void> | null = null;
  private reconnectTabs = new Set<string>();
  private loadingSessions = new Map<string, symbol>();
  /** The request for older history in flight for each session, if any. */
  private historyRequests = new Map<string, symbol>();
  private closingSessions = new Set<string>();
  private readonly pollIfVisible = (): void => {
    if (this.disposed || this.store.get().status.kind !== "connected") return;
    if (typeof document !== "undefined" && document.visibilityState !== "visible") return;
    void this.refreshSessions().catch(() => {}); // retry on the next tick
  };

  constructor(private readonly opts: ControllerOptions) {
    this.clock = opts.clock ?? realClock;
    this.endpoint = endpointFor(opts.location, opts.token);
    this.store = createStore<UiState>({
      app: emptyApp, loginEnabled: null, status: { kind: "connecting" }, error: null, approvals: [], notices: [], providers: null, sessionProviders: {},
    });
  }

  // ---- lifecycle -----------------------------------------------------------------

  start(): void {
    if (typeof window !== "undefined") {
      window.addEventListener("focus", this.pollIfVisible);
    }
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", this.pollIfVisible);
    }
    this.connect();
  }

  setSpeechEnabled(enabled: boolean): void {
    this.speechEnabled = enabled;
    if (enabled) unlockSpeech();
    else stopSpeech();
  }

  dispose(): void {
    this.disposed = true;
    this.generation++;
    if (typeof window !== "undefined") {
      window.removeEventListener("focus", this.pollIfVisible);
    }
    if (typeof document !== "undefined") {
      document.removeEventListener("visibilitychange", this.pollIfVisible);
    }
    this.stopSessionPoll();
    if (this.reconnectTimer !== null) this.clock.clearTimeout(this.reconnectTimer);
    for (const t of this.replayTimers.values()) this.clock.clearTimeout(t);
    this.replayTimers.clear();
    this.client?.closed(new Error("disposed"));
    this.client = null;
    this.promptCounts.clear();
    this.loadingSessions.clear();
    this.historyRequests.clear();
    this.closingSessions.clear();
  }

  private connect(): void {
    if (this.disposed) return;
    const gen = ++this.generation;
    this.set({ status: this.attempt === 0 ? { kind: "connecting" } : { kind: "reconnecting", attempt: this.attempt } });

    let opened = false;
    let client: AcpClient | null = null;
    const socket = this.opts.openSocket(this.endpoint.url, {
      onOpen: () => {
        if (gen !== this.generation || !client) return;
        opened = true;
        void this.afterOpen(client, gen);
      },
      onMessage: (text) => {
        if (gen === this.generation) client?.receive(text);
      },
      onClose: (code, reason) => {
        if (gen !== this.generation) return;
        client?.closed(new Error(`connection closed (${code}${reason ? `: ${reason}` : ""})`));
        this.onClosed(opened, code);
      },
    });
    client = new AcpClient(socket, {
      onUpdate: (sid, u) => this.onUpdate(sid, u),
      onCheckpoint: (sid, checkpoint) => this.onCheckpoint(sid, checkpoint),
      onQueueProgress: (sid, clientId, status, requestId) => this.setApp(app => queueProgress(app, sid, clientId, status, requestId)),
      onPermissionRequest: (req) => this.onPermission(req),
      ...(isSpeechSupported()
        ? {
            clientTools: [SPEAK_TOOL_SCHEMA],
            onExtToolRequest: (method, params) => {
              if (method === SPEAK_TOOL_NAME) {
                return speakText(params, () => this.speechEnabled || loadSpeechEnabled());
              }
              return Promise.reject(new Error(`unsupported extension tool: ${method}`));
            },
          }
        : {}),
      onProtocolWarning: (m) => console.warn(m),
    });
    this.client = client;
  }

  private async afterOpen(client: AcpClient, gen: number): Promise<void> {
    try {
      await client.initialize();
      if (gen !== this.generation || client !== this.client) return;
      this.attempt = 0;
      this.set({ status: { kind: "connected" }, error: null, attachmentCapabilities: client.attachmentCapabilities });
      void this.learnWhetherLoginIsEnabled();
      this.startSessionPoll();
      // Like later background polls, a failed initial scan retries next tick.
      await this.refreshSessions().catch(() => {});
    } catch (e) {
      if (this.client === client && gen === this.generation) this.set({ error: message(e) });
    } finally {
      if (this.client === client && this.store.get().status.kind === "connected") {
        void this.refreshProviders();
      }
    }
  }

  private startSessionPoll(): void {
    if (this.pollTimer !== null) return;
    if (this.disposed) return;
    this.pollTimer = this.clock.setTimeout(() => {
      this.pollTimer = null;
      if (this.disposed || this.store.get().status.kind !== "connected") return;
      this.pollIfVisible();
      this.startSessionPoll();
    }, Controller.SESSION_POLL_MS);
  }

  private stopSessionPoll(): void {
    this.listRequest = null;
    if (this.pollTimer !== null) {
      this.clock.clearTimeout(this.pollTimer);
      this.pollTimer = null;
    }
  }

  private onClosed(wasOpen: boolean, code: number): void {
    this.stopSessionPoll();
    this.reconnectTabs = new Set(this.store.get().app.openOrder);
    this.client = null;
    this.set({ attachmentCapabilities: noAttachments });
    this.promptCounts.clear();
    this.loadingSessions.clear();
    this.historyRequests.clear();
    this.closingSessions.clear();
    this.setApp(app => ({...app, open: Object.fromEntries(Object.entries(app.open).map(([id, s]) => [id, {...lostTrack(s), queued: [], busy: false, pending: 0, ...(s.history && { history: { ...s.history, loading: false } })}]))}));
    // Nothing waiting on the user can be answered over a dead socket.
    this.failPendingApprovals();
    if (wasOpen && code === CLOSE_SESSION_ENDED) {
      // A login session that ends is not a network blip; reconnecting would just
      // be refused again.
      this.requireLogin("session_ended");
      return;
    }
    if (!wasOpen) {
      // Refused (or never reached) before opening. A browser reports every failed
      // handshake the same way, so ask the server what is going on.
      void this.diagnoseRefusal();
      return;
    }
    this.scheduleReconnect();
  }

  /** Decides what a handshake that never opened means. */
  private async diagnoseRefusal(): Promise<void> {
    const gen = this.generation;
    const first = this.attempt === 0;
    const probe: Probe = this.opts.auth ? await this.opts.auth.probe() : "disabled";
    // A newer connection attempt (or disposal) has superseded this one.
    if (this.disposed || gen !== this.generation) return;
    switch (probe) {
      case "enabled":
        this.set({ loginEnabled: true });
        // Refused on a reconnect means a session that had been working has ended
        // (the close frame can be lost on the way); only a first attempt is a plain refusal.
        this.requireLogin(first ? "refused" : "session_ended");
        return;
      case "disabled":
        // No login here: a refusal on the first try means a missing or wrong token.
        // Later failures are more likely the server going away, so keep trying.
        if (first) {
          this.attempt = 1;
          this.set({ status: { kind: "unauthorized" } });
        } else {
          this.scheduleReconnect();
        }
        return;
      case "forbidden":
        this.set({ status: { kind: "failed", message: "The server refused this page: it is being opened from an address the server does not allow." } });
        return;
      case "unreachable":
        this.scheduleReconnect();
        return;
    }
  }

  /**
   * Shows the sign-in form. Everything from the signed-in session is dropped
   * first: a sign-in screen must not sit in front of someone else's transcripts,
   * sessions or pending questions, and the next person to sign in may not be the
   * same one.
   */
  private requireLogin(reason: LoginReason): void {
    this.attempt = 1;
    this.failPendingApprovals();
    for (const t of this.replayTimers.values()) this.clock.clearTimeout(t);
    this.replayTimers.clear();
    this.stopSessionPoll();
    this.reconnectTabs.clear();
    this.answered.clear();
    this.loadingSessions.clear();
    this.closingSessions.clear();
    this.set({ app: emptyApp, providers: null, sessionProviders: {}, error: null, notices: [], status: { kind: "login_required", reason } });
  }

  /** Learns once per connection whether to offer "Sign out". Never throws. */
  private async learnWhetherLoginIsEnabled(): Promise<void> {
    const auth = this.opts.auth;
    if (!auth) {
      this.set({ loginEnabled: false });
      return;
    }
    const gen = this.generation;
    const probe = await auth.probe();
    if (this.disposed || gen !== this.generation) return;
    if (probe === "enabled") this.set({ loginEnabled: true });
    else if (probe === "disabled") this.set({ loginEnabled: false });
  }

  /** Submits the sign-in form. The password is passed straight through and never kept. */
  async signIn(username: string, password: string): Promise<LoginResult> {
    const auth = this.opts.auth;
    if (!auth) return { kind: "disabled" };
    const result = await auth.login(username, password);
    if (result.kind === "ok" && !this.disposed) {
      this.set({ loginEnabled: true });
      this.retryNow();
    }
    return result;
  }

  /** Ends the login session and returns to the sign-in form. */
  async signOut(): Promise<void> {
    const auth = this.opts.auth;
    if (!auth || this.disposed) return;
    // Take the socket down ourselves first, so the server's own close (it closes
    // a socket whose session was revoked) is not mistaken for an expiry.
    this.generation++;
    if (this.reconnectTimer !== null) {
      this.clock.clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.client?.closed(new Error("signed out"));
    this.client = null;
    this.promptCounts.clear();
    this.requireLogin("signed_out");
    await auth.logout();
  }

  private scheduleReconnect(): void {
    if (this.disposed) return;
    this.attempt++;
    const delay = BACKOFF_MS[Math.min(this.attempt - 1, BACKOFF_MS.length - 1)]!;
    this.set({ status: { kind: "reconnecting", attempt: this.attempt } });
    this.reconnectTimer = this.clock.setTimeout(() => {
      this.reconnectTimer = null;
      this.connect();
    }, delay);
  }

  /** Called after the user signs in: try the connection again from scratch. */
  retryNow(): void {
    if (this.disposed) return;
    if (this.reconnectTimer !== null) {
      this.clock.clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.attempt = 0;
    this.connect();
  }

  // ---- inbound ---------------------------------------------------------------------

  private onUpdate(sessionId: string, update: SessionUpdate): void {
    this.setApp((app) => applyToSession(app, sessionId, update, this.clock.now()));
    // A `permission_resolved` for an approval we are showing closes its dialog.
    if (update.kind === "permission_resolved") {
      this.explainSettled(update.resolved);
      this.dropApproval(update.resolved.approvalId);
      return;
    }
    // Any update on a session still replaying pushes its "finished" deadline out.
    if (!this.loadingSessions.has(sessionId) && this.store.get().app.open[sessionId]?.replaying) this.armReplayTimer(sessionId);
  }

  private onCheckpoint(sessionId: string, checkpoint: Checkpoint): void {
    const { app, missed } = reachCheckpoint(this.store.get().app, sessionId, checkpoint);
    this.setApp(() => app);
    if (missed) void this.load(sessionId, { activate: false, activeOnly: true });
  }

  private armReplayTimer(sessionId: string): void {
    const existing = this.replayTimers.get(sessionId);
    if (existing !== undefined) this.clock.clearTimeout(existing);
    this.replayTimers.set(
      sessionId,
      this.clock.setTimeout(() => {
        this.replayTimers.delete(sessionId);
        this.setApp((app) => endReplay(app, sessionId));
      }, REPLAY_QUIET_MS),
    );
  }

  // ---- approvals ---------------------------------------------------------------------

  private onPermission(request: PermissionRequest): Promise<PermissionOutcome> {
    return new Promise<PermissionOutcome>((resolve) => {
      const key = request.approvalId ?? `req-${this.clock.now()}-${request.toolCallId}`;
      // The same approval can be re-sent (a reconnect replays it): keep one dialog,
      // and let the newest request be the one that is answered.
      this.resolvers.get(key)?.({ outcome: "cancelled" });
      this.resolvers.set(key, resolve);
      this.set({
        approvals: [
          ...this.store.get().approvals.filter((a) => (a.request.approvalId ?? "") !== (request.approvalId ?? "\u0000")),
          { request, received: this.clock.now() },
        ],
      });
    });
  }

  /** Tells the user what happened to a prompt they were shown or had answered. */
  private explainSettled(resolved: PermissionResolved): void {
    const label = (request: PermissionRequest | undefined) =>
      request?.options.find((o) => o.optionId === resolved.optionId)?.name;
    const pending = this.store.get().approvals.find((a) => a.request.approvalId === resolved.approvalId);
    if (pending) {
      // We were still showing it: say why it went away.
      this.addNotice(settledText(resolved.outcome, label(pending.request)), "info");
      return;
    }
    const mine = this.answered.get(resolved.approvalId);
    if (mine) {
      this.answered.delete(resolved.approvalId);
      // We answered, but another device was first and its answer is the one that
      // counted. Only worth saying if they differ -- otherwise nothing is surprising.
      if (resolved.outcome === "answered" && resolved.optionId !== undefined && resolved.optionId !== mine.optionId) {
        const theirs = mine.names.get(resolved.optionId) ?? resolved.optionId;
        this.addNotice(`Your answer (${mine.label}) was not used: another device answered first (${theirs}).`, "warn");
      }
    }
  }

  private addNotice(text: string, tone: "info" | "warn"): void {
    const id = ++this.noticeSeq;
    this.set({ notices: [...this.store.get().notices, { id, text, tone }] });
    this.clock.setTimeout(() => this.dismissNotice(id), NOTICE_MS);
  }

  dismissNotice(id: number): void {
    const current = this.store.get().notices;
    if (current.some((n) => n.id === id)) this.set({ notices: current.filter((n) => n.id !== id) });
  }

  private remember(request: PermissionRequest, outcome: PermissionOutcome): void {
    if (request.approvalId === null || outcome.outcome !== "selected") return;
    const label = request.options.find((o) => o.optionId === outcome.optionId)?.name ?? outcome.optionId;
    const names = new Map(request.options.map((o) => [o.optionId, o.name] as const));
    this.answered.set(request.approvalId, { optionId: outcome.optionId, label, names });
    // Winners are never told anything, so entries would otherwise pile up.
    while (this.answered.size > MAX_REMEMBERED_ANSWERS) {
      const oldest = this.answered.keys().next().value;
      if (oldest === undefined) break;
      this.answered.delete(oldest);
    }
  }

  /** The user answered an approval. */
  answerApproval(request: PermissionRequest, outcome: PermissionOutcome): void {
    const key = request.approvalId ?? this.keyFor(request);
    const resolve = key ? this.resolvers.get(key) : undefined;
    if (!resolve) return; // already settled (answered elsewhere, or the socket dropped)
    this.remember(request, outcome);
    this.resolvers.delete(key!);
    this.dropApproval(request.approvalId, request);
    resolve(outcome);
  }

  private keyFor(request: PermissionRequest): string | undefined {
    for (const key of this.resolvers.keys()) if (key.endsWith(`-${request.toolCallId}`)) return key;
    return undefined;
  }

  private dropApproval(approvalId: string | null, request?: PermissionRequest): void {
    this.set({
      approvals: this.store.get().approvals.filter((a) =>
        approvalId !== null ? a.request.approvalId !== approvalId : a.request !== request,
      ),
    });
    if (approvalId !== null) {
      // Settled elsewhere: release the pending reply so nothing is left waiting.
      const resolve = this.resolvers.get(approvalId);
      if (resolve) {
        this.resolvers.delete(approvalId);
        resolve({ outcome: "cancelled" });
      }
    }
  }

  private failPendingApprovals(): void {
    for (const resolve of this.resolvers.values()) resolve({ outcome: "cancelled" });
    this.resolvers.clear();
    this.set({ approvals: [] });
  }

  // ---- actions -------------------------------------------------------------------------

  async refreshSessions(): Promise<void> {
    // Focus, visibilitychange and timer ticks often arrive together. Share a
    // single scan. A local create/close/delete invalidates any older snapshot.
    if (this.listRequest) return this.listRequest;
    const client = this.requireClient();
    const request = client.listSessions().then((sessions) => {
      if (this.client !== client || this.listRequest !== request) return;
      const before = this.store.get().app;
      this.setApp((app) => setSessionList(app, sessions));
      const app = this.store.get().app;
      const previouslyActive = new Set(before.sessions.filter(s => s.active).map(s => s.id));
      for (const s of app.sessions) {
        if (this.closingSessions.has(s.id)) continue;
        const reconnect = this.reconnectTabs.has(s.id);
        if (s.active === false && previouslyActive.has(s.id) && app.open[s.id]) {
          // A different client closed this session. Ignore late load replies.
          this.loadingSessions.delete(s.id);
          this.setApp(a => closeTab(a, s.id));
          continue;
        }
        const local = this.promptCounts.has(s.id);
        // A reconnect can miss the beginning of a streamed answer. Replay once
        // at idle to recover the full transcript without submitting another prompt.
        const finished = s.running === false && app.open[s.id]?.busy && !local;
        if ((s.active && !s.delegate && !app.open[s.id]) || reconnect || (finished && s.active)) {
          void this.load(s.id, { activate: false, activeOnly: s.active === true });
        }
        if (!local && s.running !== undefined && this.store.get().app.open[s.id]?.busy !== s.running) {
          this.setApp(a => setBusy(a, s.id, s.running === true));
        }
      }
      this.reconnectTabs.clear();
    });
    this.listRequest = request;
    try {
      await request;
    } finally {
      if (this.listRequest === request) this.listRequest = null;
    }
  }

  async refreshProviders(sessionId?: string): Promise<void> {
    try {
      const client = this.requireClient();
      const providers = await client.listProviders(sessionId);
      if (this.client !== client || (sessionId && !this.store.get().app.open[sessionId])) return;
      const current = this.store.get().app.activeId;
      let updates: Partial<UiState> = current === sessionId || !current || (!sessionId && !this.store.get().providers) ? { providers } : {};
      if (sessionId) {
        this.setApp(app => setThinkingLevel(app, sessionId, providers.active.thinkingLevel ?? null));
        const label = providers.active.providerName || providers.active.providerType || providers.defaultProvider || "default";
        updates = { ...updates, sessionProviders: {
          ...this.store.get().sessionProviders,
          [sessionId]: { label, model: providers.active.model || providers.defaultModel },
        }};
      }
      this.set(updates);
    } catch {
      // Older servers without `_cc.leafai/provider/list` simply omit the provider list.
    }
  }

  async newSession(provider?: NewProviderInput, projectFolder?: string, projectId?: string): Promise<string | null> {
    const cwd = (projectFolder ?? this.opts.cwd ?? "").trim();
    if (!cwd) {
      this.set({ error: "Select a project folder before creating a session." });
      return null;
    }
    return this.guarded(async (client) => {
      const created = await client.newSession(cwd, projectId);
      if (this.client !== client) return null;
      this.setApp((app) => setThinkingLevel(setModes(openSession(app, created.id, "Untitled"), created.id, created.modes), created.id, created.thinkingLevel ?? null));
      if (provider) {
        const res = await client.setProvider({ sessionId: created.id, ...provider } as ProviderSetInput);
        if (this.client !== client) return null;
        const label = "providerName" in provider ? provider.providerName : (res.providerType || provider.providerType);
        this.set({
          sessionProviders: {
            ...this.store.get().sessionProviders,
            [created.id]: { label, model: res.model || provider.model || "" },
          },
        });
      }
      void this.refreshProviders(created.id);
      this.listRequest = null;
      await this.refreshSessions();
      return created.id;
    });
  }

  async setProvider(sessionId: string, provider: NewProviderInput): Promise<boolean> {
    const res = await this.guarded(async (client) => {
      const applied = await client.setProvider({ sessionId, ...provider } as ProviderSetInput);
      const label = "providerName" in provider ? provider.providerName : (applied.providerType || provider.providerType);
      this.set({
        sessionProviders: {
          ...this.store.get().sessionProviders,
          [sessionId]: { label, model: applied.model || provider.model || "" },
        },
      });
      void this.refreshProviders(sessionId);
      return true;
    });
    return res === true;
  }

  async setThinkingLevel(id: string, value: string): Promise<void> {
    await this.guarded(async client => {
      const level = await client.setThinkingLevel(id, value);
      if (this.client === client) this.setApp(app => setThinkingLevel(app, id, level));
    });
  }

  async load(id: string, options?: { activate?: boolean; activeOnly?: boolean }): Promise<void> {
    const activate = options?.activate ?? true;
    const client = this.client;
    if (!client || this.loadingSessions.has(id) || this.closingSessions.has(id)) return;
    const token = Symbol(id);
    this.loadingSessions.set(id, token);
    const current = () => this.client === client && this.loadingSessions.get(id) === token;
    // Loading a session that is already on screen (after a reconnect, or once a turn
    // seen only in part has ended) must bring back everything that was showing, not
    // just the newest page: the server is told the oldest message we had.
    const shown = this.store.get().app.open[id];
    const since = shown?.history?.cursor ?? null;
    // What is on screen up to the last message known to be complete stays there, and only
    // what came after it is asked for.
    const after = client.supportsResume ? shown?.synced?.cursor ?? null : null;
    if (after) this.setApp(app => activate ? activateSession(app, id) : app);
    else {
      // A page of older history asked for before belongs to the transcript this replaces.
      this.historyRequests.delete(id);
      this.setApp(app => beginReplay(app, id, activate));
    }
    try {
      // A continuous stream might never leave a quiet gap for the replay timer.
      const replayFirst = options?.activeOnly === true &&
        this.store.get().app.sessions.some(s => s.id === id && s.running);
      const loaded = await client.loadSession(id, this.cwdFor(id), options?.activeOnly, replayFirst, { limit: HISTORY_PAGE, since, after });
      if (!current()) return;
      const messages = loaded.messages;
      if (messages) {
        if (!messages.resumed) this.historyRequests.delete(id);
        this.setApp(app => {
          const next = catchUp(setThinkingLevel(setModes(app, id, loaded.modes), id, loaded.thinkingLevel ?? null), id, messages, this.clock.now());
          return messages.resumed ? next : setHistory(next, id, loaded.history ?? null);
        });
        if (activate) this.set({ error: null });
        void this.refreshProviders(id);
        return;
      }
      this.setApp(app => setHistory(setThinkingLevel(setModes(app, id, loaded.modes), id, loaded.thinkingLevel ?? null), id, loaded.history ?? null));
      if (replayFirst) this.setApp(app => endReplay(app, id));
      else this.armReplayTimer(id);
      if (activate) this.set({ error: null });
      void this.refreshProviders(id);
    } catch (e) {
      if (!current()) return;
      // A tab opened optimistically must not block later discovery or retry.
      this.setApp(app => closeTab(app, id));
      if (activate) this.set({ error: message(e) });
    } finally {
      if (current()) this.loadingSessions.delete(id);
    }
  }

  /**
   * Fetches the page of `id`'s history before what is showing and puts it in front.
   * Does nothing when there is nothing older, or a request is already under way.
   * Resolves to whether there may be more to fetch after this.
   */
  async loadOlder(id: string, limit = HISTORY_PAGE): Promise<boolean> {
    const client = this.client;
    const session = this.store.get().app.open[id];
    const history = session?.history;
    if (!client || !session || !history?.hasMore || !history.cursor) return false;
    if (session.replaying || this.loadingSessions.has(id) || this.historyRequests.has(id)) return false;
    const token = Symbol(id);
    this.historyRequests.set(id, token);
    const current = () => this.client === client && this.historyRequests.get(id) === token;
    this.setApp(app => setHistoryLoading(app, id, true));
    try {
      const page = await client.sessionHistory(id, history.cursor, limit);
      if (!current()) return false;
      this.setApp(app => prependHistory(app, id, page.updates, page, this.clock.now()));
      return page.hasMore;
    } catch (e) {
      if (!current()) return false;
      if (cursorIsGone(e)) {
        // A compaction folded everything before what is showing into a summary:
        // there is no older page any more, and asking again would not find one.
        this.setApp(app => setHistory(app, id, { hasMore: false, cursor: null }));
        this.addNotice(t.historyCompacted, "info");
      } else {
        this.setApp(app => setHistoryLoading(app, id, false, true));
      }
      return false;
    } finally {
      if (this.historyRequests.get(id) === token) this.historyRequests.delete(id);
    }
  }

  /** Pages back until all of `id`'s history is loaded, for views that need the whole of it. */
  async loadAllHistory(id: string): Promise<void> {
    while (await this.loadOlder(id, HISTORY_BULK_PAGE)) { /* until the beginning, or a failure */ }
  }

  private cwdFor(id: string): string {
    return this.store.get().app.sessions.find((s) => s.id === id)?.cwd || (this.opts.cwd ?? "");
  }

  async send(id: string, text: string, immediate = false, attachments: readonly Attachment[] = []): Promise<void> {
    const trimmed = text.trim();
    if (!trimmed && !attachments.length) return;
    await this.guarded(async (client) => {
      this.promptCounts.set(id, (this.promptCounts.get(id) ?? 0) + 1);
      const summary = [trimmed, attachmentSummary(attachments)].filter(Boolean).join("\n\n");
      const clientId = client.supportsQueuePromotion && !immediate ? String(++this.nextPromptId) : undefined;
      this.setApp((app) => setBusy(clientId === undefined ? addLocalUserMessage(app, id, summary) : addQueuedPrompt(app, id, clientId, summary), id, true, Math.max(0, (this.promptCounts.get(id) ?? 1) - 1)));
      try {
        const reason = await client.prompt(id, trimmed, immediate, clientId, attachments.map(file => file.block));
        if (clientId !== undefined && this.client === client && this.store.get().app.open[id]?.queued?.some(p => p.clientId === clientId) && reason === "cancelled") {
          this.addNotice("Queued message was removed before execution.", "info");
        }
      } finally {
        if (this.client === client) {
          if (clientId !== undefined) this.setApp(app => removeQueuedPrompt(app, id, clientId));
          const remaining = Math.max(0, (this.promptCounts.get(id) ?? 1) - 1);
          if (remaining) this.promptCounts.set(id, remaining);
          else this.promptCounts.delete(id);
          this.setApp((app) => setBusy(app, id, remaining > 0, Math.max(0, remaining - 1)));
        }
      }
    });
  }

  async promotePrompt(id: string, requestId: string): Promise<void> {
    const entry = this.store.get().app.open[id]?.queued?.find(p => p.requestId === requestId);
    if (!entry || entry.promoting || entry.removing) return;
    await this.guarded(async client => {
      this.setApp(app => setPromoting(app, id, requestId, true));
      try {
        const promoted = await client.promotePrompt(id, requestId);
        if (this.client !== client) return;
        if (promoted) this.setApp(app => setPromoting(app, id, requestId, false, true));
        else this.addNotice("The message is no longer queued; the running turn was not interrupted.", "info");
      } finally {
        if (this.client === client) this.setApp(app => setPromoting(app, id, requestId, false));
      }
    });
  }

  async removeQueuedPrompt(id: string, requestId: string): Promise<void> {
    const entry = this.store.get().app.open[id]?.queued?.find(p => p.requestId === requestId);
    if (!entry || entry.promoting || entry.removing) return;
    await this.guarded(async client => {
      if (!client.supportsQueueDequeue) return;
      this.setApp(app => setRemoving(app, id, requestId, true));
      try {
        const removed = await client.dequeuePrompt(id, requestId);
        if (this.client !== client) return;
        if (removed) this.setApp(app => setRemoving(app, id, requestId, false, true));
        else this.addNotice("The message is no longer queued.", "info");
      } finally {
        if (this.client === client) this.setApp(app => setRemoving(app, id, requestId, false));
      }
    });
  }

  stop(id: string): void {
    this.client?.cancel(id);
  }

  async setMode(id: string, modeId: string): Promise<void> {
    await this.guarded(async (client) => {
      await client.setMode(id, modeId);
      this.setApp((app) => applyToSession(app, id, { kind: "mode", modeId }, this.clock.now()));
    });
  }

  async remove(id: string): Promise<void> {
    await this.guarded(async (client) => {
      await client.deleteSession(id);
      if (this.client !== client) return;
      this.listRequest = null;
      this.loadingSessions.delete(id);
      this.reconnectTabs.delete(id);
      this.setApp((app) => removeSession(app, id));
    });
  }

  select(id: string): void {
    const { app } = this.store.get();
    if (app.activeId === id && app.open[id]) return;
    if (app.open[id]) {
      this.setApp((a) => activateSession(a, id));
      void this.refreshProviders(id);
      return;
    }
    void this.load(id);
  }

  closeTab(id: string): void {
    this.setApp((app) => closeTab(app, id));
    this.loadingSessions.delete(id);
    this.reconnectTabs.delete(id);
    if (!this.client || this.closingSessions.has(id)) return;
    // A delegation keeps running in the background; only its tab goes away.
    if (this.store.get().app.sessions.some(s => s.id === id && s.delegate)) return;
    this.closingSessions.add(id);
    void this.guarded(async (client) => {
      try {
        await client.closeSession(id);
      } finally {
        if (this.client === client) {
          this.closingSessions.delete(id);
          this.listRequest = null;
        }
      }
    });
  }

  async listProjects(includeArchived = false): Promise<import("../acp/client").ProjectRecord[]> {
    return this.requireClient().listProjects(includeArchived);
  }

  async createProject(input: {
    directory: string;
    name: string;
    description?: string;
  }): Promise<import("../acp/client").ProjectRecord> {
    return this.requireClient().createProject(input);
  }

  async updateProject(
    id: string,
    patch: {
      name?: string;
      description?: string;
      archived?: boolean;
      expectedRevision?: number;
      config?: import("../acp/client").ProjectConfig;
    },
  ): Promise<import("../acp/client").ProjectRecord> {
    return this.requireClient().updateProject(id, patch);
  }

  async discoverProjects(): Promise<import("../acp/client").DiscoverProjectsResult> {
    return this.requireClient().discoverProjects();
  }

  async importProjects(directories: string[]): Promise<import("../acp/client").ImportProjectsResult> {
    return this.requireClient().importProjects(directories);
  }

  async createProjectDir(sessionId: string | null, path: string, name: string): Promise<{root:string;path:string}> {
    return this.requireClient().createProjectDir(sessionId, path, name);
  }

  async listProjectDirs(sessionId: string | null, path = ""): Promise<import("../acp/client").ProjectDirResult> {
    return this.requireClient().listProjectDirs(sessionId, path);
  }

  async listDir(sessionId: string, path = ""): Promise<ListDirResult> {
    return this.requireClient().listDir(sessionId, path);
  }

  async readFile(sessionId: string, path: string): Promise<ReadFileResult> {
    return this.requireClient().readFile(sessionId, path);
  }

  async getWorkspaceInventory(sessionId?: string | null): Promise<import("../acp/client").WorkspaceInventory> {
    return this.requireClient().getWorkspaceInventory(sessionId);
  }

  delegationHistory(ids: string[]) {
    return this.requireClient().delegationHistory(ids);
  }

  async getScheduler(sessionId: string): Promise<import("../acp/client").ScheduledTimer[]> {
    return this.requireClient().getScheduler(sessionId);
  }

  async listWorkspaceSchedules(limit = 100) {
    return this.requireClient().listWorkspaceSchedules(limit);
  }

  async createWorkspaceSchedule(input: Parameters<AcpClient["createWorkspaceSchedule"]>[0]) {
    return this.requireClient().createWorkspaceSchedule(input);
  }

  async updateWorkspaceSchedule(input: Parameters<AcpClient["updateWorkspaceSchedule"]>[0]) {
    return this.requireClient().updateWorkspaceSchedule(input);
  }

  async triggerWorkspaceSchedule(scheduleId: string, occurrenceKey: string) {
    return this.requireClient().triggerWorkspaceSchedule(scheduleId, occurrenceKey);
  }

  async listWorkspaceDelegations(filter?: Parameters<AcpClient["listWorkspaceDelegations"]>[0]) {
    return this.requireClient().listWorkspaceDelegations(filter);
  }

  async createWorkspaceDelegation(input: Parameters<AcpClient["createWorkspaceDelegation"]>[0]) {
    return this.requireClient().createWorkspaceDelegation(input);
  }

  async updateWorkspaceDelegationStatus(input: Parameters<AcpClient["updateWorkspaceDelegationStatus"]>[0]) {
    return this.requireClient().updateWorkspaceDelegationStatus(input);
  }

  async retryWorkspaceDelegation(id: string, requestId: string) {
    return this.requireClient().retryWorkspaceDelegation(id, requestId);
  }

  async getPlan(sessionId: string): Promise<PlanItem[]> {
    return this.requireClient().getPlan(sessionId);
  }

  // ---- plumbing -------------------------------------------------------------------------

  private requireClient(): AcpClient {
    if (!this.client || this.client.isClosed) throw new Error("not connected");
    return this.client;
  }

  /** Runs `fn`, turning a failure into a visible error instead of an unhandled rejection. */
  private async guarded<T>(fn: (client: AcpClient) => Promise<T>): Promise<T | null> {
    try {
      const result = await fn(this.requireClient());
      if (this.store.get().error) this.set({ error: null });
      return result;
    } catch (e) {
      if (!this.disposed) this.set({ error: message(e) });
      return null;
    }
  }

  private set(partial: Partial<UiState>): void {
    this.store.update((s) => ({ ...s, ...partial }));
  }

  private setApp(fn: (app: AppState) => AppState): void {
    this.store.update((s) => {
      const app = fn(s.app);
      return app === s.app ? s : { ...s, app };
    });
  }
}

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}
