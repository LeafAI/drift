import { describe, expect, test } from "bun:test";
import { isAttachmentAllowed, validatePeerEndpoint, type AttachmentPolicy } from "./PeersPanel";

describe("PeersPanel endpoint validation & attachment policy", () => {
  test("rejects malformed endpoints and invalid ports", () => {
    expect(validatePeerEndpoint("acp+tls://example.com", 7400)).toContain("scheme");
    expect(validatePeerEndpoint("127.0.0.1", 0)).toContain("65535");
    expect(validatePeerEndpoint("127.0.0.1", 7400)).toBeNull();
  });

  test("enforces scoped and peer-level attachment allow/deny policies", () => {
    const policies = new Map<string, AttachmentPolicy>([
      ["peer-a", "deny"],
      ["peer-a:sess-1", "allow"],
    ]);
    expect(isAttachmentAllowed(policies, "peer-a", "sess-1")).toBe(true);
    expect(isAttachmentAllowed(policies, "peer-a", "sess-2")).toBe(false);
    expect(isAttachmentAllowed(policies, "peer-b", "sess-1")).toBe(true);
  });
});
