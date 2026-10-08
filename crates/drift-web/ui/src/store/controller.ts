/**
 * Ties the socket, the ACP client and the state together.
 *
 * Everything with a side effect that the UI needs -- connecting, loading a
 * session, sending a prompt, stopping one -- lives here, behind a small set of
 * methods, so the components stay declarative and this can be tested against a
 * fake socket and a fake clock.
 */

import { AcpClient, type PermissionRequest, type PermissionOutcome } from "../acp/client";
import { settledText } from "../approval/model";
import type { OpenSocket } from "../acp/socket";
import type { PermissionResolved, SessionUpdate } from "../acp/types";
import { endpointFor, type Endpoint, type Location } from "../lib/connection-url";
import {
  addLocalUserMessage, applyToSession, beginReplay, emptyApp, endReplay, openSession,
  removeSession, setBusy, setModes, setSessionList, type AppState,
} from "./model";
import { createStore, type Store } from "./store";

export type ConnectionStatus =
  | { readonly kind: "connecting" }
  | { readonly kind: "connected" }
  /** Between attempts; `attempt` counts consecutive failures. */
  | { readonly kind: "reconnecting"; readonly attempt: number }
  /** The server refused us (no valid login / bad token): reconnecting would loop. */
  | { readonly kind: "unauthorized" }
  /** The login session ended while we were connected. */
  | { readonly kind: "session_ended" }
  | { readonly kind: "failed"; readonly message: string };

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

export interface UiState {
  readonly app: AppState;
  readonly status: ConnectionStatus;
  readonly error: string | null;
  /** Approvals waiting for the user, oldest first. */
  readonly approvals: readonly PendingApproval[];
  readonly notices: readonly Notice[];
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
  /** Working directory for new sessions; empty lets the server choose its own. */
  readonly cwd?: string;
}

/** WebSocket close code drift uses when a login session ends (Policy). */
export const CLOSE_SESSION_ENDED = 1008;
const REPLAY_QUIET_MS = 250;
const NOTICE_MS = 8000;
/** How many of our own answers to remember, to tell the user if another device's won. */
const MAX_REMEMBERED_ANSWERS = 50;
const BACKOFF_MS = [500, 1000, 2000, 4000, 8000, 15000];

const realClock: Clock = {
  now: () => Date.now(),
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (h) => clearTimeout(h as ReturnType<typeof setTimeout>),
};

export class Controller {
  readonly store: Store<UiState>;
  private client: AcpClient | null = null;
  private readonly endpoint: Endpoint;
  private readonly clock: Clock;
  private attempt = 0;
  private reconnectTimer: unknown = null;
  private replayTimers = new Map<string, unknown>();
  private disposed = false;
  private generation = 0;
  private resolvers = new Map<string, (outcome: PermissionOutcome) => void>();
  /** What we answered, by approval id, so a different winner can be reported. */
  private answered = new Map<string, { optionId: string; label: string; names: ReadonlyMap<string, string> }>();
  private noticeSeq = 0;

  constructor(private readonly opts: ControllerOptions) {
    this.clock = opts.clock ?? realClock;
    this.endpoint = endpointFor(opts.location, opts.token);
    this.store = createStore<UiState>({ app: emptyApp, status: { kind: "connecting" }, error: null, approvals: [], notices: [] });
  }

  // ---- lifecycle -----------------------------------------------------------------

  start(): void {
    this.connect();
  }

  dispose(): void {
    this.disposed = true;
    this.generation++;
    if (this.reconnectTimer !== null) this.clock.clearTimeout(this.reconnectTimer);
    for (const t of this.replayTimers.values()) this.clock.clearTimeout(t);
    this.replayTimers.clear();
    this.client?.closed(new Error("disposed"));
    this.client = null;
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
      onPermissionRequest: (req) => this.onPermission(req),
      onProtocolWarning: (m) => console.warn(m),
    });
    this.client = client;
  }

  private async afterOpen(client: AcpClient, gen: number): Promise<void> {
    try {
      await client.initialize();
      if (gen !== this.generation) return;
      this.attempt = 0;
      this.set({ status: { kind: "connected" }, error: null });
      await this.refreshSessions();
      // After a reconnect, bring back whatever was open: its history is replayed
      // and any approval that was waiting is re-sent by the server.
      const active = this.store.get().app.activeId;
      if (active) await this.load(active);
    } catch (e) {
      if (gen === this.generation) this.set({ error: message(e) });
    }
  }

  private onClosed(wasOpen: boolean, code: number): void {
    this.client = null;
    // Nothing waiting on the user can be answered over a dead socket.
    this.failPendingApprovals();
    if (code === CLOSE_SESSION_ENDED && wasOpen) {
      // A login session that ends is not a network blip; reconnecting would just
      // be refused again. Let the UI ask the user to sign in.
      this.set({ status: { kind: "session_ended" } });
      return;
    }
    if (!wasOpen && this.attempt === 0 && code === 1006) {
      // Refused before ever opening. For a server with login, the handshake is
      // answered 401, which the browser reports only as an abnormal close; the
      // login screen decides what to do, so surface it rather than spin.
      this.attempt = 1;
      this.set({ status: { kind: "unauthorized" } });
      return;
    }
    this.scheduleReconnect();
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
    if (this.store.get().app.open[sessionId]?.replaying) this.armReplayTimer(sessionId);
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
    const client = this.requireClient();
    const sessions = await client.listSessions();
    this.setApp((app) => setSessionList(app, sessions));
  }

  async newSession(): Promise<string | null> {
    return this.guarded(async (client) => {
      const created = await client.newSession(this.opts.cwd ?? "");
      this.setApp((app) => setModes(openSession(app, created.id, "Untitled"), created.id, created.modes));
      await this.refreshSessions();
      this.setApp((app) => ({ ...app, activeId: created.id }));
      return created.id;
    });
  }

  async load(id: string): Promise<void> {
    await this.guarded(async (client) => {
      this.setApp((app) => beginReplay(app, id));
      this.armReplayTimer(id);
      const loaded = await client.loadSession(id, this.cwdFor(id));
      this.setApp((app) => setModes(app, id, loaded.modes));
    });
  }

  private cwdFor(id: string): string {
    return this.store.get().app.sessions.find((s) => s.id === id)?.cwd || (this.opts.cwd ?? "");
  }

  async send(id: string, text: string): Promise<void> {
    const trimmed = text.trim();
    if (!trimmed) return;
    await this.guarded(async (client) => {
      this.setApp((app) => setBusy(addLocalUserMessage(app, id, trimmed), id, true));
      try {
        await client.prompt(id, trimmed);
      } finally {
        this.setApp((app) => setBusy(app, id, false));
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
      this.setApp((app) => removeSession(app, id));
    });
  }

  select(id: string): void {
    if (this.store.get().app.activeId === id && this.store.get().app.open[id]) return;
    void this.load(id);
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
