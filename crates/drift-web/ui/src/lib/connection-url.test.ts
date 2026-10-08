import { describe, expect, test } from "bun:test";
import { endpointFor, tokenFromHash, withoutToken } from "./connection-url";

describe("token in the fragment", () => {
  test("is read from the hash", () => {
    expect(tokenFromHash("#token=s3cret")).toBe("s3cret");
    expect(tokenFromHash("token=s3cret")).toBe("s3cret");
    expect(tokenFromHash("#a=1&token=abc&b=2")).toBe("abc");
  });
  test("absent or empty means no token", () => {
    for (const h of ["", "#", "#x=1", "#token=", "#token"]) expect(tokenFromHash(h)).toBeNull();
  });
  test("percent-encoded values are decoded", () => {
    expect(tokenFromHash("#token=a%2Fb%3Dc")).toBe("a/b=c");
  });
  test("is removed from the address bar, other parameters kept", () => {
    expect(withoutToken("#token=abc")).toBe("");
    expect(withoutToken("#a=1&token=abc&b=2")).toBe("#a=1&b=2");
    expect(withoutToken("#a=1")).toBe("#a=1");
    expect(withoutToken("")).toBe("");
  });
});

describe("endpoint", () => {
  test("a plain page uses ws and the same host", () => {
    expect(endpointFor({ protocol: "http:", host: "127.0.0.1:8700", hash: "" }, null)).toEqual({
      url: "ws://127.0.0.1:8700/acp", token: null });
  });
  test("a page served over TLS must use wss, never downgrade", () => {
    expect(endpointFor({ protocol: "https:", host: "drift.example.com", hash: "" }, null).url).toBe("wss://drift.example.com/acp");
  });
  test("the token is sent as an encoded query parameter", () => {
    const e = endpointFor({ protocol: "http:", host: "h:1", hash: "" }, "a b&c=d/é");
    expect(e.url).toBe("ws://h:1/acp?token=a%20b%26c%3Dd%2F%C3%A9");
    expect(new URL(e.url).searchParams.get("token")).toBe("a b&c=d/é");
    expect(e.token).toBe("a b&c=d/é");
  });
});
