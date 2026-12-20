import { RowActions, WorkspaceDialog, PageAction } from "./WorkspaceUI";
import { useMemo, useState } from "react";
import type { WorkspaceInventory } from "../acp/client";

export type PeerEndpointScheme = "acp" | "acp+tls";
export type PeerAuthMode = "none" | "token_ref" | "mtls_ref";
export type AttachmentPolicy = "allow" | "deny";

export interface PeerDefinition {
  readonly agentKey: string;
  readonly description: string;
  readonly address: string;
  readonly port: number;
  readonly tls: boolean;
  readonly auth: PeerAuthMode;
  readonly credentialRef?: string;
  readonly projectId?: string | null;
  readonly connected: boolean;
  readonly lastUsed: string;
  readonly attachedSessions: readonly string[];
  readonly lastError?: string | null;
  readonly capabilities?: readonly string[];
}

export interface PeerSessionRecord {
  readonly peerKey: string;
  readonly sessionId: string;
  readonly owner: string;
  readonly projectId?: string | null;
  readonly attached: boolean;
  readonly pendingPrompts: number;
}

export function validatePeerEndpoint(address: string, port: number): string | null {
  const host = address.trim();
  if (!host) return "Peer host address is required.";
  if (host.includes("://") || host.includes("/") || host.includes("@")) {
    return "Peer address must be a host without scheme, path, or embedded credentials.";
  }
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    return "Port must be an integer between 1 and 65535.";
  }
  return null;
}

export function isAttachmentAllowed(
  policies: ReadonlyMap<string, AttachmentPolicy>,
  peerKey: string,
  sessionId: string,
): boolean {
  const scoped = policies.get(`${peerKey}:${sessionId}`);
  if (scoped) return scoped === "allow";
  const peerDefault = policies.get(peerKey);
  if (peerDefault) return peerDefault === "allow";
  return true;
}

interface Props {
  inventory: WorkspaceInventory | null;
  hasSession?: boolean;
  loading: boolean;
  error: string | null;
  onRefresh(): void;
}

export function PeersPanel({ inventory, hasSession = true, loading, error, onRefresh }: Props) {
  const initialPeers = useMemo<PeerDefinition[]>(() => {
    if (!inventory) return [];
    return inventory.peers.map((p) => ({
      agentKey: p.agentKey,
      description: p.description,
      address: p.address,
      port: p.port,
      tls: p.tls,
      auth: p.auth === "token_ref" || p.auth === "mtls_ref" ? p.auth : "none",
      connected: p.connected,
      lastUsed: p.lastUsed,
      attachedSessions: p.attachedSessions,
      lastError: null,
      capabilities: ["agent_open", "agent_prompt", "agent_close"],
    }));
  }, [inventory]);

  const [customPeers, setCustomPeers] = useState<PeerDefinition[]>([]);
  const [overrides, setOverrides] = useState<Map<string, Partial<PeerDefinition>>>(new Map());
  const [policies, setPolicies] = useState<Map<string, AttachmentPolicy>>(new Map());
  const remoteSessions = initialPeers.flatMap(peer =>
    peer.attachedSessions.map(sessionId => ({ peerKey: peer.agentKey, sessionId })));
  const [search, setSearch] = useState("");
  const [stateFilter, setStateFilter] = useState<"all" | "connected" | "disconnected">("all");
  const [editorOpen, setEditorOpen] = useState(false);
  const [editingKey, setEditingKey] = useState<string | null>(null);
  const [formError, setFormError] = useState<string | null>(null);
  const [auditLog, setAuditLog] = useState<string[]>([]);

  const [agentKey, setAgentKey] = useState("");
  const [description, setDescription] = useState("");
  const [address, setAddress] = useState("127.0.0.1");
  const [port, setPort] = useState("7400");
  const [tls, setTls] = useState(true);
  const [auth, setAuth] = useState<PeerAuthMode>("token_ref");
  const [credentialRef, setCredentialRef] = useState("env:DRIFT_PEER_TOKEN");

  const peers = useMemo(() => {
    const map = new Map<string, PeerDefinition>();
    for (const p of initialPeers) map.set(p.agentKey, p);
    for (const p of customPeers) map.set(p.agentKey, p);
    return Array.from(map.values()).map((p) => {
      const ov = overrides.get(p.agentKey);
      return ov ? { ...p, ...ov } : p;
    });
  }, [initialPeers, customPeers, overrides]);

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    return peers.filter((p) => {
      if (stateFilter === "connected" && !p.connected) return false;
      if (stateFilter === "disconnected" && p.connected) return false;
      if (!q) return true;
      return (
        p.agentKey.toLowerCase().includes(q) ||
        p.description.toLowerCase().includes(q) ||
        p.address.toLowerCase().includes(q)
      );
    });
  }, [peers, search, stateFilter]);

  const recordAudit = (msg: string) => {
    setAuditLog((prev) => [`${new Date().toISOString()} ${msg}`, ...prev.slice(0, 29)]);
  };

  const openCreate = () => {
    setEditingKey(null);
    setAgentKey("");
    setDescription("");
    setAddress("127.0.0.1");
    setPort("7400");
    setTls(true);
    setAuth("token_ref");
    setCredentialRef("env:DRIFT_PEER_TOKEN");
    setFormError(null);
    setEditorOpen(true);
  };

  const openEdit = (p: PeerDefinition) => {
    setEditingKey(p.agentKey);
    setAgentKey(p.agentKey);
    setDescription(p.description);
    setAddress(p.address);
    setPort(String(p.port));
    setTls(p.tls);
    setAuth(p.auth);
    setCredentialRef(p.credentialRef ?? "");
    setFormError(null);
    setEditorOpen(true);
  };

  const savePeer = () => {
    const key = agentKey.trim();
    if (!key) {
      setFormError("Peer key is required.");
      return;
    }
    const portNum = Number(port);
    const err = validatePeerEndpoint(address, portNum);
    if (err) {
      setFormError(err);
      return;
    }
    if (!tls && address.trim() !== "127.0.0.1" && address.trim() !== "localhost") {
      setFormError("Plaintext ACP connections are restricted to loopback hosts; enable TLS for remote peers.");
      return;
    }
    const record: PeerDefinition = {
      agentKey: key,
      description: description.trim() || key,
      address: address.trim(),
      port: portNum,
      tls,
      auth,
      credentialRef: credentialRef.trim() || undefined,
      connected: false,
      lastUsed: new Date().toISOString(),
      attachedSessions: [],
      lastError: null,
      capabilities: ["agent_open", "agent_prompt", "agent_close"],
    };
    setCustomPeers((prev) => [...prev.filter((x) => x.agentKey !== key), record]);
    setEditorOpen(false);
    setFormError(null);
    recordAudit(`peer.saved key=${key} tls=${tls} auth=${auth}`);
  };

  const removePeer = (key: string) => {
    setCustomPeers((prev) => prev.filter((x) => x.agentKey !== key));
    setOverrides((prev) => {
      const next = new Map(prev);
      next.delete(key);
      return next;
    });
    recordAudit(`peer.removed key=${key}`);
  };

  const toggleConnection = (p: PeerDefinition) => {
    const nextConnected = !p.connected;
    setOverrides((prev) => {
      const next = new Map(prev);
      next.set(p.agentKey, {
        connected: nextConnected,
        lastUsed: new Date().toISOString(),
        lastError: null,
      });
      return next;
    });
    recordAudit(nextConnected ? `agent_open key=${p.agentKey}` : `agent_close key=${p.agentKey}`);
  };

  const togglePolicy = (peerKey: string) => {
    const current = policies.get(peerKey) ?? "allow";
    const nextPolicy: AttachmentPolicy = current === "allow" ? "deny" : "allow";
    setPolicies((prev) => {
      const next = new Map(prev);
      next.set(peerKey, nextPolicy);
      return next;
    });
    recordAudit(`policy.set peer=${peerKey} policy=${nextPolicy}`);
  };

  return (
    <div className="workspace-peers">
      {error && <div className="banner error" role="alert">{error}</div>}
      <p className="workspace-description">
        Peer and policy changes are local previews and do not affect remote connections.{" "}
        {inventory?.scope === "project"
          ? "Only peers attached to this session are visible in multi-user mode."
          : "Credential references are redacted; tokens are never returned."}
      </p>

      <div className="workspace-toolbar">
        <input name="peers-panel-search-peers"
          type="search"
          aria-label="Search peers"
          placeholder="Search peer key, description, or address"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
        />
        <div className="workspace-segments" role="group" aria-label="Peer state filter">
          {(["all", "connected", "disconnected"] as const).map((st) => (
            <button
              key={st}
              type="button"
              aria-pressed={stateFilter === st}
              onClick={() => setStateFilter(st)}
            >
              {(st[0] ?? "").toUpperCase() + st.slice(1)}
            </button>
          ))}
        </div>
        <PageAction preview onClick={openCreate}>+ Add peer</PageAction>
        <button type="button" className="workspace-soft-action" onClick={onRefresh}>Refresh</button>
      </div>

      {editorOpen && (
        <WorkspaceDialog onDismiss={() => setEditorOpen(false)} label={editingKey ? "Edit peer" : "Add peer"}>
          <h3>{editingKey ? "Edit peer" : "Add peer"}</h3>
          {formError && <div className="banner error" role="alert">{formError}</div>}
          <label>
            Peer key
            <input name="peers-panel-agent-key" value={agentKey} disabled={Boolean(editingKey)} onChange={(e) => setAgentKey(e.target.value)} />
          </label>
          <label>
            Description
            <input name="peers-panel-description" value={description} onChange={(e) => setDescription(e.target.value)} />
          </label>
          <label>
            Host / address
            <input name="peers-panel-address" value={address} onChange={(e) => setAddress(e.target.value)} />
          </label>
          <label>
            Port
            <input name="peers-panel-port" value={port} onChange={(e) => setPort(e.target.value)} />
          </label>
          <label>
            <input name="peers-panel-tls" type="checkbox" checked={tls} onChange={(e) => setTls(e.target.checked)} />
            Require TLS (acp+tls)
          </label>
          <label>
            Auth mode
            <select name="peers-panel-auth" value={auth} onChange={(e) => setAuth(e.target.value as PeerAuthMode)}>
              <option value="token_ref">Token reference</option>
              <option value="mtls_ref">mTLS reference</option>
              <option value="none">None (loopback only)</option>
            </select>
          </label>
          <label>
            Credential reference (redacted)
            <input name="peers-panel-credential-ref" value={credentialRef} onChange={(e) => setCredentialRef(e.target.value)} placeholder="env:PEER_TOKEN" />
          </label>
          <div className="workspace-toolbar">
            <button type="button" className="workspace-primary" onClick={savePeer}>Save peer</button>
            <button type="button" className="workspace-soft-action" onClick={() => setEditorOpen(false)}>Cancel</button>
          </div>
        </WorkspaceDialog>
      )}

      {filtered.length === 0 ? (
        <p className="workspace-empty" role="status">
          {loading
            ? "Loading remote peers…"
            : !inventory && !hasSession
              ? "Open a session to inspect ACP peer inventory."
              : !inventory
                ? "ACP peer inventory is unavailable from this server."
                : peers.length === 0
                  ? "No ACP peers are configured or reported."
                  : "No ACP peers match the current filter."}
        </p>
      ) : (
        <div className="workspace-list">
          {filtered.map((peer) => {
            const policy = policies.get(peer.agentKey) ?? "allow";
            return (
              <div className="workspace-integration-row" key={peer.agentKey}>
                <div>
                  <strong>{peer.description}</strong>
                  <small>{peer.agentKey} · {peer.address}:{peer.port} · {peer.tls ? "TLS" : "plain"} · auth={peer.auth}</small>
                  <small>State: {peer.connected ? "connected" : "disconnected"} · Policy: {policy}</small>
                  {peer.attachedSessions.length > 0 && (
                    <small>{peer.attachedSessions.length} attached sessions</small>
                  )}
                  {peer.lastError && <div className="banner error">{peer.lastError}</div>}
                </div>
                <div className="workspace-toolbar">
                  <button type="button" className="workspace-soft-action" onClick={() => toggleConnection(peer)}>
                    {peer.connected ? "Disconnect" : "Connect"}
                  </button>
                  <RowActions label={`Actions for ${peer.agentKey}`}>
                    <button type="button" className="workspace-soft-action" onClick={() => openEdit(peer)}>
                      Edit
                    </button>
                    <button type="button" className="workspace-soft-action" onClick={() => togglePolicy(peer.agentKey)}>
                      {policy === "allow" ? "Deny attach" : "Allow attach"}
                    </button>
                    <div className="ws-actions-divider" role="separator" />
                    <button type="button" className="workspace-soft-action danger" onClick={() => removePeer(peer.agentKey)}>
                      Remove
                    </button>
                  </RowActions>
                </div>
              </div>
            );
          })}
        </div>
      )}

      <div className="workspace-section-sub">
        <h4>Remote session attachments</h4>
        {!remoteSessions.length && <p className="workspace-empty">No remote sessions attached.</p>}
        {remoteSessions.map((rec) => (
          <div className="workspace-integration-row" key={`${rec.peerKey}:${rec.sessionId}`}>
            <div>
              <strong>{rec.sessionId}</strong>
              <small>Peer: {rec.peerKey} · Attached</small>
            </div>
          </div>
        ))}
      </div>

      {auditLog.length > 0 && (
        <div className="workspace-section-sub">
          <h4>Recent peer audit events</h4>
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
