/**
 * A minimal JSON-RPC 2.0 connection.
 *
 * It knows nothing about sockets: it is handed a `send` function and fed
 * received text. That keeps it testable without a network, and keeps the
 * browser's `WebSocket` in one thin adapter (socket.ts).
 *
 * Deliberately tolerant. A frame it cannot make sense of is reported and
 * skipped, never thrown: the server is allowed to grow new notification kinds
 * and new `_meta` keys, and an older page must keep working against it.
 */

export type RpcId = number | string;

export class RpcError extends Error {
  readonly code: number;
  readonly data: unknown;
  constructor(code: number, message: string, data?: unknown) {
    super(message);
    this.name = "RpcError";
    this.code = code;
    this.data = data;
  }
}

/** JSON-RPC error codes used here. */
export const METHOD_NOT_FOUND = -32601;
export const INTERNAL_ERROR = -32603;

export interface RpcHandlers {
  /** A notification from the server. Unknown methods should be ignored. */
  onNotification(method: string, params: unknown): void;
  /**
   * A request from the server. Resolve with the result, or throw (an
   * `RpcError` keeps its code). Absent, the request is answered
   * "method not found" rather than left hanging.
   */
  onRequest?(method: string, params: unknown): Promise<unknown>;
  /** A frame that could not be understood. Never fatal. */
  onMalformed?(text: string, reason: string): void;
}

interface Pending {
  readonly method: string;
  resolve(value: unknown): void;
  reject(error: Error): void;
}

type Frame = Record<string, unknown>;

function isObject(value: unknown): value is Frame {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isId(value: unknown): value is RpcId {
  return typeof value === "number" || typeof value === "string";
}

export class RpcConnection {
  private nextId = 1;
  private readonly pending = new Map<RpcId, Pending>();
  private closedWith: Error | null = null;

  constructor(
    private readonly sendText: (text: string) => void,
    private readonly handlers: RpcHandlers,
  ) {}

  /** Sends a request and resolves with its result. */
  request<T = unknown>(method: string, params?: unknown): Promise<T> {
    if (this.closedWith) return Promise.reject(this.closedWith);
    const id = this.nextId++;
    return new Promise<T>((resolve, reject) => {
      this.pending.set(id, { method, resolve: (v) => resolve(v as T), reject });
      try {
        this.sendText(JSON.stringify({ jsonrpc: "2.0", id, method, params }));
      } catch (e) {
        this.pending.delete(id);
        reject(e instanceof Error ? e : new Error(String(e)));
      }
    });
  }

  /** Sends a notification (no reply expected). */
  notify(method: string, params?: unknown): void {
    if (this.closedWith) return;
    this.sendText(JSON.stringify({ jsonrpc: "2.0", method, params }));
  }

  /** Feeds one received text frame. */
  receive(text: string): void {
    let frame: unknown;
    try {
      frame = JSON.parse(text);
    } catch (e) {
      this.handlers.onMalformed?.(text, `not JSON: ${e instanceof Error ? e.message : String(e)}`);
      return;
    }
    if (!isObject(frame)) {
      this.handlers.onMalformed?.(text, "not a JSON object");
      return;
    }
    const { method, id } = frame;
    if (typeof method === "string") {
      if (id === undefined || id === null) {
        this.handlers.onNotification(method, frame.params);
      } else if (isId(id)) {
        void this.answerRequest(id, method, frame.params);
      } else {
        this.handlers.onMalformed?.(text, "request id is neither a number nor a string");
      }
      return;
    }
    if (isId(id)) {
      this.settle(id, frame);
      return;
    }
    this.handlers.onMalformed?.(text, "neither a request, a notification nor a response");
  }

  /** The transport went away: every outstanding request fails, and new ones too. */
  close(reason: Error): void {
    if (this.closedWith) return;
    this.closedWith = reason;
    const outstanding = [...this.pending.values()];
    this.pending.clear();
    for (const p of outstanding) p.reject(reason);
  }

  get isClosed(): boolean {
    return this.closedWith !== null;
  }

  private settle(id: RpcId, frame: Frame): void {
    const entry = this.pending.get(id);
    if (!entry) {
      // A reply to something we never asked, or already gave up on.
      return;
    }
    this.pending.delete(id);
    if (isObject(frame.error)) {
      const { code, message, data } = frame.error;
      entry.reject(
        new RpcError(
          typeof code === "number" ? code : INTERNAL_ERROR,
          typeof message === "string" ? message : `${entry.method} failed`,
          data,
        ),
      );
    } else {
      entry.resolve(frame.result);
    }
  }

  private async answerRequest(id: RpcId, method: string, params: unknown): Promise<void> {
    const handler = this.handlers.onRequest;
    if (!handler) {
      this.reply({ id, error: { code: METHOD_NOT_FOUND, message: `method not found: ${method}` } });
      return;
    }
    try {
      this.reply({ id, result: await handler.call(this.handlers, method, params) });
    } catch (e) {
      if (e instanceof RpcError) {
        this.reply({ id, error: { code: e.code, message: e.message, data: e.data } });
      } else {
        this.reply({
          id,
          error: { code: INTERNAL_ERROR, message: e instanceof Error ? e.message : String(e) },
        });
      }
    }
  }

  private reply(body: { id: RpcId } & ({ result: unknown } | { error: unknown })): void {
    if (this.closedWith) return;
    try {
      this.sendText(JSON.stringify({ jsonrpc: "2.0", ...body }));
    } catch (e) {
      console.warn("could not answer a server request", e);
    }
  }
}
