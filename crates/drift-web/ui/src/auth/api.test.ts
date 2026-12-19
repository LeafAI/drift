import { describe, expect, test } from "bun:test";
import {
  CSRF_HEADER, MAX_RETRY_SECONDS, MIN_RETRY_SECONDS, browserAuthApi, login, loginMessage, logout, probeLogin, retrySeconds, signInMethods, oauthStartPath,
  type Fetch,
} from "./api";

type Call = { url: string; init: RequestInit };
function fake(respond: (call: Call) => Response | Promise<Response>) {
  const calls: Call[] = [];
  const f: Fetch = async (url, init) => {
    calls.push({ url, init });
    return respond({ url, init });
  };
  return { f, calls };
}
const res = (status: number, body: unknown = null, headers: Record<string, string> = {}) =>
  new Response(body === null ? null : typeof body === "string" ? body : JSON.stringify(body), { status, headers });

describe("how requests are made", () => {
  test("a login is a same-origin JSON POST carrying the CSRF header", async () => {
    const { f, calls } = fake(() => res(200, { ok: true }));
    await login(f, "alice", "pw");
    const { url, init } = calls[0]!;
    expect(url).toBe("/auth/login");
    expect(init.method).toBe("POST");
    expect(init.credentials).toBe("same-origin");
    expect(init.cache).toBe("no-store");
    expect(init.redirect).toBe("error");
    const h = init.headers as Record<string, string>;
    expect(h["Content-Type"]).toBe("application/json");
    expect(h[CSRF_HEADER]).toBe("1");
    expect(JSON.parse(init.body as string)).toEqual({ username: "alice", password: "pw" });
  });

  test("the url is a relative path, so the password can only go to the page's own server", async () => {
    const { f, calls } = fake(() => res(200));
    await login(f, "a", "b");
    await logout(f);
    await probeLogin(f);
    for (const c of calls) expect(c.url.startsWith("/")).toBe(true);
    for (const c of calls) expect(c.url.includes("//")).toBe(false);
  });

  test("a password with quotes, unicode and control characters is sent exactly", async () => {
    const { f, calls } = fake(() => res(200));
    const pw = 'p"a\\ss\n\t世界 😀 </script>';
    await login(f, "u", pw);
    expect(JSON.parse(calls[0]!.init.body as string).password).toBe(pw);
  });
});

describe("login results", () => {
  const r = (status: number, body?: unknown, headers?: Record<string, string>) =>
    login(fake(() => res(status, body ?? null, headers)).f, "u", "p");

  test("200 is success", async () => expect(await r(200, { ok: true })).toEqual({ kind: "ok" }));
  test("401 is invalid credentials", async () => expect(await r(401, { error: "x" })).toEqual({ kind: "invalid" }));
  test("503 is busy", async () => expect(await r(503)).toEqual({ kind: "busy" }));
  test("400 is a bad request", async () => expect(await r(400)).toEqual({ kind: "bad_request" }));
  test("403 is a refused origin", async () => expect(await r(403)).toEqual({ kind: "forbidden" }));
  test("404 means login is not enabled", async () => expect(await r(404)).toEqual({ kind: "disabled" }));
  test("anything else reports its status", async () => expect(await r(502)).toEqual({ kind: "error", status: 502 }));

  test("a network failure is 'unreachable', not an exception", async () => {
    const f: Fetch = async () => { throw new TypeError("Failed to fetch"); };
    expect(await login(f, "u", "p")).toEqual({ kind: "unreachable" });
  });

  test("429 carries the wait from the body", async () => {
    expect(await r(429, { error: "too many", retry_after_seconds: 29 })).toEqual({ kind: "throttled", retryAfterSeconds: 29 });
  });
  test("429 falls back to the Retry-After header, then to a default", async () => {
    expect(await r(429, {}, { "Retry-After": "12" })).toEqual({ kind: "throttled", retryAfterSeconds: 12 });
    expect(await r(429, "not json")).toEqual({ kind: "throttled", retryAfterSeconds: 30 });
  });
});

describe("retrySeconds", () => {
  test("is clamped: never zero, never a day", () => {
    expect(retrySeconds({ retry_after_seconds: 0 }, null)).toBe(30);
    expect(retrySeconds({ retry_after_seconds: -5 }, null)).toBe(30);
    expect(retrySeconds({ retry_after_seconds: 0.2 }, null)).toBe(MIN_RETRY_SECONDS);
    expect(retrySeconds({ retry_after_seconds: 86_400 }, null)).toBe(MAX_RETRY_SECONDS);
    expect(retrySeconds({ retry_after_seconds: 29.1 }, null)).toBe(30);
  });
  test("garbage in either place is ignored", () => {
    expect(retrySeconds({ retry_after_seconds: "soon" }, "later")).toBe(30);
    expect(retrySeconds(null, null)).toBe(30);
    expect(retrySeconds({ retry_after_seconds: NaN }, "7")).toBe(7);
    expect(retrySeconds({ retry_after_seconds: Infinity }, "9")).toBe(9);
  });
});

describe("probing for login", () => {
  const probe = (status: number) => probeLogin(fake(() => res(status)).f);

  test("a malformed-credentials refusal (400) means login is enabled", async () => expect(await probe(400)).toBe("enabled"));
  test("404 means there is no login", async () => expect(await probe(404)).toBe("disabled"));
  test("403 means the server refused this page's origin", async () => expect(await probe(403)).toBe("forbidden"));
  test("a 5xx is 'unreachable', not a claim about login", async () => {
    expect(await probe(502)).toBe("unreachable");
    expect(await probe(500)).toBe("unreachable");
  });
  test("an odd 2xx or 3xx is not mistaken for 'enabled'", async () => {
    expect(await probe(200)).toBe("disabled");
    expect(await probe(401)).toBe("disabled");
    expect(await probe(429)).toBe("disabled");
  });
  test("a network error is 'unreachable'", async () => {
    const f: Fetch = async () => { throw new TypeError("net"); };
    expect(await probeLogin(f)).toBe("unreachable");
  });
  test("a host without a gate advertises disabled login without a failed POST", async () => {
    const { f, calls } = fake(() => res(200, { enabled: false, password: false, oauth: [] }));
    expect(await probeLogin(f)).toBe("disabled");
    expect(calls).toHaveLength(1);
  });
  test("the probe sends no credentials at all", async () => {
    const { f, calls } = fake(() => res(200, {password: false, oauth: ["github"]}));
    expect(await probeLogin(f)).toBe("enabled");
    expect(calls).toHaveLength(1);
    expect(calls[0]!.url).toBe("/auth/methods");
    expect(calls[0]!.init.body).toBeUndefined();
  });
});

describe("logout", () => {
  test("posts to the logout endpoint with the CSRF header", async () => {
    const { f, calls } = fake(() => res(200, { ok: true }));
    await logout(f);
    expect(calls[0]!.url).toBe("/auth/logout");
    expect((calls[0]!.init.headers as Record<string, string>)[CSRF_HEADER]).toBe("1");
  });
  test("never throws, even offline", async () => {
    const f: Fetch = async () => { throw new TypeError("offline"); };
    await expect(logout(f)).resolves.toBeUndefined();
  });
});

describe("browserAuthApi", () => {
  test("bundles the three calls over one fetch", async () => {
    const { f, calls } = fake(() => res(200));
    const api = browserAuthApi(f);
    await api.probe();
    await api.login("u", "p");
    await api.logout();
    expect(calls.map((c) => c.url)).toEqual(["/auth/methods", "/auth/login", "/auth/logout"]);
  });
});

describe("messages", () => {
  test("every failure has one, and none echoes a credential", () => {
    const results = [
      { kind: "invalid" }, { kind: "throttled", retryAfterSeconds: 29 }, { kind: "busy" }, { kind: "bad_request" },
      { kind: "forbidden" }, { kind: "disabled" }, { kind: "unreachable" }, { kind: "error", status: 502 },
    ] as const;
    for (const r of results) expect(loginMessage(r).length).toBeGreaterThan(5);
    expect(loginMessage({ kind: "ok" })).toBe("");
    expect(loginMessage({ kind: "throttled", retryAfterSeconds: 29 })).toContain("29");
  });
  test("a wrong username and a wrong password get the same message", () => {
    expect(loginMessage({ kind: "invalid" })).toBe("Invalid username or password.");
  });
});

describe("sign-in discovery", () => {
  test("only configured recognized providers appear, in stable order", async () => {
    const {f,calls} = fake(() => res(200, {password:true,oauth:["gitlab","google","github","google","https://evil.test"]}));
    expect(await signInMethods(f)).toEqual({password:true,oauth:["google","github","gitlab"]});
    expect(calls[0]!.url).toBe("/auth/methods");
    expect(calls[0]!.init.method).toBe("GET");
    expect(calls[0]!.init.cache).toBe("no-store");
    expect(oauthStartPath("gitlab")).toBe("/auth/oauth/gitlab/start");
  });
  test("OAuth-only and password-only remain distinct", async () => {
    expect(await signInMethods(fake(() => res(200,{password:false,oauth:["gitlab"]})).f)).toEqual({password:false,oauth:["gitlab"]});
    expect(await signInMethods(fake(() => res(200,{password:true,oauth:[]})).f)).toEqual({password:true,oauth:[]});
    expect(await signInMethods(fake(() => res(404)).f)).toEqual({password:true,oauth:[]});
  });
  test("invalid discovery and server errors fail visibly", async () => {
    await expect(signInMethods(fake(() => res(200,{password:"yes",oauth:[]})).f)).rejects.toThrow();
    await expect(signInMethods(fake(() => res(503)).f)).rejects.toThrow();
  });
});
