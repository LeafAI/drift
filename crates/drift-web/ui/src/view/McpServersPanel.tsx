import { WorkspaceDialog, PageAction } from "./WorkspaceUI";
import { useMemo, useState } from "react";
import type { WorkspaceInventory } from "../acp/client";

export type McpTransport = "stdio" | "http" | "sse";
export type McpScope = "global" | "project";
export type McpPrecedence = "inherited" | "overridden" | "project-only";

export interface McpServerRecord {
  readonly name: string;
  readonly scope: McpScope;
  readonly precedence: McpPrecedence;
  readonly transport: McpTransport;
  readonly enabled: boolean;
  readonly connected: boolean;
  readonly restartRequired: boolean;
  readonly endpointOrCommand: string;
  readonly secretRef?: string;
  readonly authFlow?: "none" | "env_ref" | "oauth";
  readonly toolNames: readonly string[];
  readonly description?: string;
  readonly lastError?: string | null;
}

const SUPPORTED_TRANSPORTS = new Set<string>(["stdio", "http", "sse"]);
const SENSITIVE_PATTERNS = [
  /bearer\s+[a-z0-9._-]+/gi,
  /(api[_-]?key|token|secret|password|authorization)\s*[:=]\s*[^\s,;]+/gi,
];

export function redactSensitiveText(input: string): string {
  let out = input;
  for (const pat of SENSITIVE_PATTERNS) {
    out = out.replace(pat, "[REDACTED]");
  }
  return out;
}

export function validateMcpServerConfig(
  name: string,
  transport: string,
  endpointOrCommand: string,
): string | null {
  if (!name.trim()) return "MCP server name is required.";
  if (!SUPPORTED_TRANSPORTS.has(transport)) {
    return `Unsupported transport "${transport}". Supported transports: stdio, http, sse.`;
  }
  const target = endpointOrCommand.trim();
  if (!target) return "Command or endpoint URL is required.";
  if (transport === "http" || transport === "sse") {
    if (!/^https?:\/\//i.test(target)) {
      return `${transport.toUpperCase()} transport requires an http:// or https:// endpoint.`;
    }
  }
  return null;
}

export function resolveEffectiveMcpServers(
  globalServers: readonly McpServerRecord[],
  projectServers: readonly McpServerRecord[],
): McpServerRecord[] {
  const globalsByName = new Map<string, McpServerRecord>();
  for (const s of globalServers) {
    globalsByName.set(s.name, { ...s, scope: "global", precedence: "inherited" });
  }
  const merged = new Map<string, McpServerRecord>(globalsByName);
  for (const p of projectServers) {
    const existsInGlobal = globalsByName.has(p.name);
    merged.set(p.name, {
      ...p,
      scope: "project",
      precedence: existsInGlobal ? "overridden" : "project-only",
    });
  }
  return Array.from(merged.values());
}

interface Props {
  inventory: WorkspaceInventory | null;
  hasSession?: boolean;
  loading: boolean;
  error: string | null;
  canModifyHostConfig?: boolean;
  onRefresh(): void;
}

export function McpServersPanel({
  inventory,
  hasSession = true,
  loading,
  error,
  canModifyHostConfig = true,
  onRefresh,
}: Props) {
  const inventoryServers = useMemo<McpServerRecord[]>(() => {
    if (!inventory) return [];
    return inventory.mcpServers.map((s) => ({
      name: s.name,
      scope: s.scope === "project" ? "project" : "global",
      precedence: s.scope === "project" ? "project-only" : "inherited",
      transport: s.transport === "http" || s.transport === "sse" ? s.transport : "stdio",
      enabled: s.enabled,
      connected: s.enabled && s.toolNames.length > 0,
      restartRequired: false,
      endpointOrCommand: "Not reported",
      toolNames: s.toolNames,
      description: s.description,
      lastError: null,
    }));
  }, [inventory]);

  const inventoryRows = useMemo(() => resolveEffectiveMcpServers(
    inventoryServers.filter(row => row.scope === "global"),
    inventoryServers.filter(row => row.scope === "project"),
  ), [inventoryServers]);
  const [servers, setServers] = useState<McpServerRecord[]>([]);
  const [initialized, setInitialized] = useState(false);
  const effectiveList = initialized ? servers : inventoryRows;

  const [search, setSearch] = useState("");
  const [scopeFilter, setScopeFilter] = useState<"all" | McpScope>("all");
  const [toolQuery, setToolQuery] = useState("");
  const [selectedServer, setSelectedServer] = useState<string | null>(null);
  const [editorOpen, setEditorOpen] = useState(false);
  const [formError, setFormError] = useState<string | null>(null);
  const [auditLog, setAuditLog] = useState<string[]>([]);

  const [name, setName] = useState("");
  const [scope, setScope] = useState<McpScope>("project");
  const [transport, setTransport] = useState<McpTransport>("http");
  const [endpointOrCommand, setEndpointOrCommand] = useState("https://mcp.example.local/sse");
  const [authFlow, setAuthFlow] = useState<"none" | "env_ref" | "oauth">("env_ref");
  const [secretRef, setSecretRef] = useState("env:MCP_SERVER_TOKEN");
  const [description, setDescription] = useState("");

  const ensureInitialized = (): McpServerRecord[] => {
    if (initialized) return servers;
    const base = inventoryRows;
    setServers(base);
    setInitialized(true);
    return base;
  };

  const recordAudit = (msg: string) => {
    const safe = redactSensitiveText(msg);
    setAuditLog((prev) => [`${new Date().toISOString()} ${safe}`, ...prev.slice(0, 29)]);
  };

  const openAdd = () => {
    setName("");
    setScope(canModifyHostConfig ? "project" : "project");
    setTransport("http");
    setEndpointOrCommand("https://mcp.example.local/mcp");
    setAuthFlow("env_ref");
    setSecretRef("env:MCP_SERVER_TOKEN");
    setDescription("");
    setFormError(null);
    setEditorOpen(true);
  };

  const saveServer = () => {
    if (scope === "global" && !canModifyHostConfig) {
      setFormError("Unauthorized: host-wide MCP configuration requires elevated permissions.");
      recordAudit(`mcp.denied scope=global name=${name}`);
      return;
    }
    const err = validateMcpServerConfig(name, transport, endpointOrCommand);
    if (err) {
      setFormError(err);
      return;
    }
    const current = ensureInitialized();
    const trimmed = name.trim();
    const existsGlobal = current.some((s) => s.name === trimmed && s.scope === "global");
    const nextRecord: McpServerRecord = {
      name: trimmed,
      scope,
      precedence: scope === "project" ? (existsGlobal ? "overridden" : "project-only") : "inherited",
      transport,
      enabled: true,
      connected: false,
      restartRequired: true,
      endpointOrCommand: redactSensitiveText(endpointOrCommand.trim()),
      secretRef: secretRef.trim() ? redactSensitiveText(secretRef.trim()) : undefined,
      authFlow,
      toolNames: [],
      description: description.trim() || undefined,
      lastError: null,
    };
    const next = [...current.filter((s) => !(s.name === trimmed && s.scope === scope)), nextRecord];
    setServers(next);
    setEditorOpen(false);
    setFormError(null);
    recordAudit(`mcp.saved scope=${scope} name=${trimmed} transport=${transport}`);
  };

  const toggleEnabled = (srv: McpServerRecord) => {
    if (srv.scope === "global" && !canModifyHostConfig) {
      recordAudit(`mcp.toggle.denied scope=global name=${srv.name}`);
      return;
    }
    const current = ensureInitialized();
    const nextEnabled = !srv.enabled;
    setServers(
      current.map((s) =>
        s.name === srv.name && s.scope === srv.scope
          ? { ...s, enabled: nextEnabled, connected: nextEnabled, restartRequired: true }
          : s,
      ),
    );
    recordAudit(`mcp.${nextEnabled ? "enabled" : "disabled"} scope=${srv.scope} name=${srv.name}`);
  };

  const reconnectServer = (srv: McpServerRecord) => {
    const current = ensureInitialized();
    setServers(
      current.map((s) =>
        s.name === srv.name && s.scope === srv.scope
          ? { ...s, connected: s.enabled && s.toolNames.length > 0, restartRequired: false, lastError: null }
          : s,
      ),
    );
    recordAudit(`mcp.reconnect scope=${srv.scope} name=${srv.name}`);
  };

  const removeServer = (srv: McpServerRecord) => {
    if (srv.scope === "global" && !canModifyHostConfig) {
      recordAudit(`mcp.remove.denied scope=global name=${srv.name}`);
      return;
    }
    const current = ensureInitialized();
    setServers(current.filter((s) => !(s.name === srv.name && s.scope === srv.scope)));
    if (selectedServer === srv.name) setSelectedServer(null);
    recordAudit(`mcp.removed scope=${srv.scope} name=${srv.name}`);
  };

  const filteredServers = useMemo(() => {
    const q = search.trim().toLowerCase();
    return effectiveList.filter((s) => {
      if (scopeFilter !== "all" && s.scope !== scopeFilter) return false;
      if (!q) return true;
      return (
        s.name.toLowerCase().includes(q) ||
        (s.description ?? "").toLowerCase().includes(q) ||
        s.transport.toLowerCase().includes(q)
      );
    });
  }, [effectiveList, search, scopeFilter]);

  const matchingTools = useMemo(() => {
    const q = toolQuery.trim().toLowerCase();
    const rows: { server: string; scope: McpScope; tool: string; untrusted: boolean }[] = [];
    for (const s of effectiveList) {
      for (const tool of s.toolNames) {
        if (!q || tool.toLowerCase().includes(q) || s.name.toLowerCase().includes(q)) {
          rows.push({ server: s.name, scope: s.scope, tool, untrusted: true });
        }
      }
    }
    return rows;
  }, [effectiveList, toolQuery]);

  const inspected = useMemo(
    () => effectiveList.find((s) => s.name === selectedServer) ?? null,
    [effectiveList, selectedServer],
  );

  return (
    <div className="workspace-mcp">
      <p className="workspace-warning">Server changes and reconnects are local previews. They do not update the MCP runtime.</p>
      {error && <div className="banner error" role="alert">{error}</div>}
      <p className="workspace-description">
        Global and project-scoped MCP servers. Project overrides take precedence over global entries.
        Headers, tokens, and sensitive command arguments are redacted; remote tool descriptions are untrusted.
      </p>

      <div className="workspace-toolbar">
        <input name="mcp-servers-panel-search-mcp-servers"
          type="search"
          aria-label="Search MCP servers"
          placeholder="Filter servers by name or transport"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
        />
        <div className="workspace-segments" role="group" aria-label="MCP scope filter">
          {(["all", "global", "project"] as const).map((sc) => (
            <button
              key={sc}
              type="button"
              aria-pressed={scopeFilter === sc}
              onClick={() => setScopeFilter(sc)}
            >
              {(sc[0] ?? "").toUpperCase() + sc.slice(1)}
            </button>
          ))}
        </div>
        <PageAction preview onClick={openAdd}>+ Add MCP server</PageAction>
        <button type="button" className="workspace-soft-action" onClick={onRefresh}>Refresh</button>
      </div>

      {editorOpen && (
        <WorkspaceDialog onDismiss={() => setEditorOpen(false)} label="Add MCP server">
          <h3>Add MCP server</h3>
          {formError && <div className="banner error" role="alert">{formError}</div>}
          <label>
            Server name
            <input name="mcp-servers-panel-name" value={name} onChange={(e) => setName(e.target.value)} />
          </label>
          <label>
            Scope
            <select name="mcp-servers-panel-scope" value={scope} onChange={(e) => setScope(e.target.value as McpScope)}>
              <option value="project">Project</option>
              <option value="global" disabled={!canModifyHostConfig}>Global (host)</option>
            </select>
          </label>
          <label>
            Transport
            <select name="mcp-servers-panel-transport" value={transport} onChange={(e) => setTransport(e.target.value as McpTransport)}>
              <option value="http">http</option>
              <option value="sse">sse</option>
              <option value="stdio">stdio</option>
            </select>
          </label>
          <label>
            Command or endpoint URL
            <input name="mcp-servers-panel-endpoint-or-command" value={endpointOrCommand} onChange={(e) => setEndpointOrCommand(e.target.value)} />
          </label>
          <label>
            Auth flow
            <select name="mcp-servers-panel-auth-flow" value={authFlow} onChange={(e) => setAuthFlow(e.target.value as "none" | "env_ref" | "oauth")}>
              <option value="env_ref">Environment / secret reference</option>
              <option value="oauth">Existing OAuth flow</option>
              <option value="none">None</option>
            </select>
          </label>
          <label>
            Secret reference (redacted)
            <input name="mcp-servers-panel-secret-ref" value={secretRef} onChange={(e) => setSecretRef(e.target.value)} placeholder="env:MCP_TOKEN" />
          </label>
          <label>
            Description
            <input name="mcp-servers-panel-description" value={description} onChange={(e) => setDescription(e.target.value)} />
          </label>
          <div className="workspace-toolbar">
            <button type="button" className="workspace-primary" onClick={saveServer}>Save server</button>
            <button type="button" className="workspace-soft-action" onClick={() => setEditorOpen(false)}>Cancel</button>
          </div>
        </WorkspaceDialog>
      )}

      {filteredServers.length === 0 ? (
        <p className="workspace-empty" role="status">
          {loading
            ? "Loading MCP servers…"
            : !inventory && !hasSession
              ? "Open a session to inspect MCP servers and tools."
              : !inventory
                ? "MCP server inventory is unavailable from this server."
                : effectiveList.length === 0
                  ? "No MCP servers are configured or reported."
                  : "No MCP servers match the current filter."}
        </p>
      ) : (
        <div className="workspace-list">
          {filteredServers.map((srv) => (
            <div className="workspace-integration-row" key={`${srv.scope}:${srv.name}`}>
              <div>
                <strong>{srv.name}</strong>
                <small>
                  {srv.scope} · {srv.precedence} · {srv.transport} ·{" "}
                  {srv.enabled ? (srv.connected ? "tools available" : "enabled") : "disabled"}
                  {srv.restartRequired ? " · restart/reconnect required" : ""}
                </small>
                {srv.description && <small>{srv.description}</small>}
                {srv.lastError && <div className="banner error">{srv.lastError}</div>}
              </div>
              <div className="workspace-toolbar">
                <button type="button" className="workspace-soft-action" onClick={() => setSelectedServer(srv.name)}>
                  Inspect
                </button>
                <button type="button" className="workspace-soft-action" onClick={() => toggleEnabled(srv)}>
                  {srv.enabled ? "Disable" : "Enable"}
                </button>
                <button type="button" className="workspace-soft-action" onClick={() => reconnectServer(srv)}>
                  Reconnect
                </button>
                <button type="button" className="workspace-soft-action" onClick={() => removeServer(srv)}>
                  Remove
                </button>
              </div>
            </div>
          ))}
        </div>
      )}

      {inspected && (
        <div className="workspace-card" aria-label="MCP server schema inspection">
          <h3>Inspect: {inspected.name}</h3>
          <p className="workspace-description">
            Precedence: {inspected.precedence} · Auth: {inspected.authFlow ?? "Not reported"} · Endpoint:{" "}
            <code>{redactSensitiveText(inspected.endpointOrCommand)}</code>
          </p>
          <p className="workspace-description">
            Tools ({inspected.toolNames.length}):{" "}
            {inspected.toolNames.length > 0 ? inspected.toolNames.join(", ") : "none advertised"}
          </p>
        </div>
      )}

      {inventory && effectiveList.some((s) => s.toolNames.length > 0) && (
        <div className="workspace-section-sub">
          <h4>Tool inventory search (untrusted descriptions)</h4>
          <div className="workspace-toolbar">
            <input name="mcp-servers-panel-search-mcp-tools"
              type="search"
              aria-label="Search MCP tools"
              placeholder="Filter tools by name or server"
              value={toolQuery}
              onChange={(e) => setToolQuery(e.target.value)}
            />
          </div>
          {matchingTools.length === 0 ? (
            <p className="workspace-empty">No MCP tools match the query.</p>
          ) : (
            <ul className="workspace-history">
              {matchingTools.map((m) => (
                <li key={`${m.server}:${m.tool}`}>
                  <code>{m.tool}</code> ({m.server}, {m.scope}) — untrusted metadata
                </li>
              ))}
            </ul>
          )}
        </div>
      )}

      {auditLog.length > 0 && (
        <div className="workspace-section-sub">
          <h4>Redacted MCP audit log</h4>
          <ul className="workspace-history">
            {auditLog.map((entry, idx) => (
              <li key={idx}>{entry}</li>
            ))}
          </ul>
        </div>
      )}
    </div>
  );
}
