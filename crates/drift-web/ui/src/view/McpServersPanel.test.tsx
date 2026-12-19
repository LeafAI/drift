import { describe, expect, test } from "bun:test";
import {
  redactSensitiveText,
  resolveEffectiveMcpServers,
  validateMcpServerConfig,
  type McpServerRecord,
} from "./McpServersPanel";

describe("McpServersPanel validation, precedence, and redaction", () => {
  test("rejects unsupported transports and invalid HTTP endpoints", () => {
    expect(validateMcpServerConfig("fs", "grpc", "localhost:9000")).toContain("Unsupported transport");
    expect(validateMcpServerConfig("remote", "http", "ftp://example.com")).toContain("http://");
    expect(validateMcpServerConfig("remote", "http", "https://mcp.example.com/mcp")).toBeNull();
  });

  test("resolves project overrides over global MCP servers", () => {
    const globals: McpServerRecord[] = [
      { name: "github", scope: "global", precedence: "inherited", transport: "stdio", enabled: true, connected: true, restartRequired: false, endpointOrCommand: "mcp-gh", toolNames: ["list_prs"] },
    ];
    const projects: McpServerRecord[] = [
      { name: "github", scope: "project", precedence: "project-only", transport: "http", enabled: false, connected: false, restartRequired: true, endpointOrCommand: "https://proj.local/mcp", toolNames: [] },
      { name: "postgres", scope: "project", precedence: "project-only", transport: "stdio", enabled: true, connected: true, restartRequired: false, endpointOrCommand: "mcp-pg", toolNames: ["query"] },
    ];
    const merged = resolveEffectiveMcpServers(globals, projects);
    const gh = merged.find((s) => s.name === "github");
    expect(gh?.precedence).toBe("overridden");
    expect(gh?.transport).toBe("http");
    expect(merged.some((s) => s.name === "postgres" && s.precedence === "project-only")).toBe(true);
  });

  test("redacts tokens, bearer headers, and secret assignments", () => {
    const out = redactSensitiveText("Authorization: Bearer secret_123 token=abc_999");
    expect(out).not.toContain("secret_123");
    expect(out).not.toContain("abc_999");
    expect(out).toContain("[REDACTED]");
  });
});
