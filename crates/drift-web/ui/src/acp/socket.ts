/**
 * The browser `WebSocket`, adapted to the small interface the client uses.
 *
 * The only place that touches `WebSocket`. Everything else takes a `Socket`, so
 * it can be tested with a fake.
 */

import type { Socket } from "./client";

export interface SocketHandlers {
  onOpen(): void;
  onMessage(text: string): void;
  /** `code`/`reason` are the close frame's, or 1006 for an abnormal close. */
  onClose(code: number, reason: string): void;
}

export type OpenSocket = (url: string, handlers: SocketHandlers) => Socket;

export const openBrowserSocket: OpenSocket = (url, handlers) => {
  const ws = new WebSocket(url);
  ws.addEventListener("open", () => handlers.onOpen());
  ws.addEventListener("message", (e: MessageEvent) => {
    if (typeof e.data === "string") handlers.onMessage(e.data);
  });
  ws.addEventListener("close", (e: CloseEvent) => handlers.onClose(e.code, e.reason));
  return {
    send: (text) => ws.send(text),
    close: () => ws.close(),
  };
};
