/**
 * The login endpoints, as the page uses them.
 *
 * `fetch` is injected so every response shape can be tested without a server,
 * and so the one place that talks HTTP is small enough to read in a sitting.
 *
 * What is deliberately NOT here: any storage of the password or the session.
 * The password goes from the form to the request body and nowhere else; the
 * session is an HttpOnly cookie the browser holds and this code can neither
 * read nor leak.
 */

export type Fetch = (url: string, init: RequestInit) => Promise<Response>;

/** What the server said about login being enabled. */
export type Probe =
  /** The server advertises cookie authentication. */
  | "enabled"
  /** No login here (the endpoint does not exist): any refusal is about a token or origin. */
  | "disabled"
  /** The server answered but refused this page's origin. */
  | "forbidden"
  /** Nothing answered: the server is down or the network is. */
  | "unreachable";

export type LoginResult =
  | { readonly kind: "ok" }
  | { readonly kind: "invalid" }
  | { readonly kind: "throttled"; readonly retryAfterSeconds: number }
  | { readonly kind: "busy" }
  | { readonly kind: "bad_request" }
  | { readonly kind: "forbidden" }
  | { readonly kind: "disabled" }
  | { readonly kind: "unreachable" }
  | { readonly kind: "error"; readonly status: number };

export const LOGIN_PATH = "/auth/login";
export const LOGOUT_PATH = "/auth/logout";
export const METHODS_PATH = "/auth/methods";
export type OAuthProvider = "google" | "github" | "gitlab";
export interface SignInMethods {
  readonly password: boolean;
  readonly oauth: readonly OAuthProvider[];
}
const PROVIDERS: readonly OAuthProvider[] = ["google", "github", "gitlab"];

/** Discover only enabled mechanisms. Never expose account mappings or secrets. */
export async function signInMethods(fetchImpl: Fetch = (u, i) => fetch(u, i)): Promise<SignInMethods> {
  const res = await fetchMethods(fetchImpl);
  // Older password-only servers don't expose discovery.
  if (res.status === 404) return { password: true, oauth: [] };
  if (!res.ok) throw new Error("Could not discover sign-in methods");
  const value: unknown = await res.json();
  if (typeof value !== "object" || value === null || !("password" in value) ||
      typeof value.password !== "boolean" || !("oauth" in value) || !Array.isArray(value.oauth)) {
    throw new Error("Invalid sign-in configuration");
  }
  const oauth = value.oauth;
  return { password: value.password, oauth: PROVIDERS.filter(p => oauth.includes(p)) };
}

export function oauthStartPath(provider: OAuthProvider): string {
  return "/auth/oauth/" + provider + "/start";
}

/** The header the server requires on a state-changing request (a cross-site form cannot set it). */
export const CSRF_HEADER = "X-Drift-Csrf";

/** Bounds on a server-supplied wait, so a bad value cannot lock the form for a day or for zero. */
export const MIN_RETRY_SECONDS = 1;
export const MAX_RETRY_SECONDS = 3600;
const FALLBACK_RETRY_SECONDS = 30;

function post(fetchImpl: Fetch, path: string, body: string): Promise<Response> {
  return fetchImpl(path, {
    method: "POST",
    headers: { "Content-Type": "application/json", [CSRF_HEADER]: "1" },
    body,
    credentials: "same-origin",
    cache: "no-store",
    // A login endpoint that redirects is not one to follow with a password.
    redirect: "error",
  });
}

/** Seconds to wait, from the body or the `Retry-After` header, clamped to something sane. */
export function retrySeconds(body: unknown, header: string | null): number {
  const fromBody =
    typeof body === "object" && body !== null && "retry_after_seconds" in body
      ? Number((body as { retry_after_seconds: unknown }).retry_after_seconds)
      : NaN;
  const fromHeader = header === null ? NaN : Number(header);
  const raw = [fromBody, fromHeader].find((n) => Number.isFinite(n) && n > 0) ?? FALLBACK_RETRY_SECONDS;
  return Math.min(MAX_RETRY_SECONDS, Math.max(MIN_RETRY_SECONDS, Math.ceil(raw)));
}

async function jsonOf(res: Response): Promise<unknown> {
  try {
    return await res.json();
  } catch {
    return null;
  }
}

function fetchMethods(fetchImpl: Fetch) {
  return fetchImpl(METHODS_PATH, {
    method: "GET", credentials: "same-origin", cache: "no-store", redirect: "error",
  });
}

export async function probeLogin(fetchImpl: Fetch): Promise<Probe> {
  let res: Response;
  try {
    res = await fetchMethods(fetchImpl);
    if (res.status === 200) {
      const methods = await jsonOf(res);
      if (!methods || typeof methods !== "object" || !("password" in methods)
        || !("oauth" in methods) || typeof methods.password !== "boolean"
        || !Array.isArray(methods.oauth)) return "disabled";
      return "enabled" in methods && methods.enabled === false ? "disabled" : "enabled";
    }
    // Only legacy password-only servers need the empty-body probe.
    if (res.status === 404) res = await post(fetchImpl, LOGIN_PATH, "{}");
  } catch {
    return "unreachable";
  }
  if (res.status === 400) return "enabled";
  if (res.status === 404) return "disabled";
  if (res.status === 403) return "forbidden";
  // Anything else (a 5xx from a proxy, say) means we cannot say; do not claim login exists.
  return res.status >= 500 ? "unreachable" : "disabled";
}

export async function login(fetchImpl: Fetch, username: string, password: string): Promise<LoginResult> {
  let res: Response;
  try {
    res = await post(fetchImpl, LOGIN_PATH, JSON.stringify({ username, password }));
  } catch {
    return { kind: "unreachable" };
  }
  switch (res.status) {
    case 200:
      return { kind: "ok" };
    case 401:
      return { kind: "invalid" };
    case 429:
      return { kind: "throttled", retryAfterSeconds: retrySeconds(await jsonOf(res), res.headers.get("Retry-After")) };
    case 503:
      return { kind: "busy" };
    case 400:
      return { kind: "bad_request" };
    case 403:
      return { kind: "forbidden" };
    case 404:
      return { kind: "disabled" };
    default:
      return { kind: "error", status: res.status };
  }
}

/** Ends the session. Best effort: the answer does not change what the page does next. */
export async function logout(fetchImpl: Fetch): Promise<void> {
  try {
    await post(fetchImpl, LOGOUT_PATH, "{}");
  } catch {
    // Offline or refused: the page still drops its own state and its socket.
  }
}

/** The calls the controller makes, bundled so a test can supply fakes. */
export interface AuthApi {
  probe(): Promise<Probe>;
  login(username: string, password: string): Promise<LoginResult>;
  logout(): Promise<void>;
}

export function browserAuthApi(fetchImpl: Fetch = (u, i) => fetch(u, i)): AuthApi {
  return {
    probe: () => probeLogin(fetchImpl),
    login: (u, p) => login(fetchImpl, u, p),
    logout: () => logout(fetchImpl),
  };
}

/** What to tell the user about a failed sign-in. */
export function loginMessage(result: LoginResult): string {
  switch (result.kind) {
    case "ok":
      return "";
    case "invalid":
      return "Invalid username or password.";
    case "throttled":
      return `Too many attempts. Try again in ${result.retryAfterSeconds} seconds.`;
    case "busy":
      return "The server is busy. Try again in a moment.";
    case "bad_request":
      return "Enter a username and a password.";
    case "forbidden":
      return "The server refused this page. It may be opened from an address the server does not allow.";
    case "disabled":
      return "This server does not use passwords.";
    case "unreachable":
      return "Cannot reach the server.";
    case "error":
      return `Sign-in failed (HTTP ${result.status}).`;
  }
}
