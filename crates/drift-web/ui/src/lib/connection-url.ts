/**
 * Where to connect, and with what credentials.
 *
 * A server run with `--listen-secret` wants the secret as `?token=`. Typing it
 * into the address bar as a *fragment* (`#token=...`) keeps it out of every
 * request line, server log, proxy log and `Referer`: a fragment never leaves the
 * browser. The page reads it once, removes it from the address bar and history
 * entry, keeps it in memory only, and sends it on the WebSocket URL.
 */

export interface Location {
  readonly protocol: string;
  readonly host: string;
  readonly hash: string;
}

export interface Endpoint {
  /** Full `ws://` / `wss://` URL, with the token if there was one. */
  readonly url: string;
  /** The token alone, kept so a reconnect can reuse it. */
  readonly token: string | null;
}

/** Extracts `token` from a location hash such as `#token=abc&x=1`. */
export function tokenFromHash(hash: string): string | null {
  const params = new URLSearchParams(hash.startsWith("#") ? hash.slice(1) : hash);
  const token = params.get("token");
  return token && token.length > 0 ? token : null;
}

export function endpointFor(loc: Location, token: string | null): Endpoint {
  // `wss:` for a page served over TLS, `ws:` otherwise: a secure page may not
  // open an insecure socket, and this must never downgrade one.
  const scheme = loc.protocol === "https:" ? "wss:" : "ws:";
  const query = token ? `?token=${encodeURIComponent(token)}` : "";
  return { url: `${scheme}//${loc.host}/acp${query}`, token };
}

/** The address bar with the credential removed. */
export function withoutToken(hash: string): string {
  const params = new URLSearchParams(hash.startsWith("#") ? hash.slice(1) : hash);
  params.delete("token");
  const rest = params.toString();
  return rest ? `#${rest}` : "";
}
