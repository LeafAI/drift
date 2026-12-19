import { describe, expect, test } from "bun:test";
import {
  redactProviderError,
  validateProviderEndpointUrl,
  validateThinkingCapability,
} from "./ProvidersModelsPanel";

describe("ProvidersModelsPanel validation and redaction", () => {
  test("validates custom endpoint URLs and thinking capability compatibility", () => {
    expect(validateProviderEndpointUrl("custom_endpoint", "ftp://bad")).toContain("http://");
    expect(validateProviderEndpointUrl("custom_endpoint", "https://api.example.local/v1")).toBeNull();
    expect(validateThinkingCapability(false, "high")).toContain("thinking support");
    expect(validateThinkingCapability(false, "low")).toBeNull();
  });

  test("redacts API keys, bearer tokens, and query secrets in errors", () => {
    const out = redactProviderError("failed with sk-1234567890abcdef Bearer tok_xyz api_key=secret_1");
    expect(out).not.toContain("sk-1234567890abcdef");
    expect(out).not.toContain("tok_xyz");
    expect(out).not.toContain("secret_1");
  });
});
