//! Connecting MCP servers and following changes of `mcp.yaml`.

use super::*;

/// Pause after each pass through the MCP connecting queue before the next
/// pass — also the idle sleep while the queue is empty. Doubles as the
/// config-file mtime check cadence.
pub(super) const MCP_QUEUE_PAUSE: Duration = Duration::from_secs(1);

/// Maximum time a single MCP server connect attempt may take before it is
/// abandoned and the server stays on the connecting queue. Applies to both
/// reconcile-time connects and queue retries.
pub(super) const MCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Reconcile state owned by the MCP config polling task.
///
/// Tracks the last-seen modification times of the project and global config
/// files (for a cheap early-out), the set of config-sourced servers this
/// poller currently manages, and the "connecting queue" of servers whose
/// last connect attempt failed. ACP-session-provided servers are never
/// recorded here, so reconciliation never disconnects them.
#[derive(Default)]
pub(super) struct McpConfigWatch {
    pub(super) loaded: bool,
    pub(super) project_mtime: Option<SystemTime>,
    pub(super) global_mtime: Option<SystemTime>,
    /// Servers currently connected by this poller (name → connected config).
    pub(super) managed: HashMap<String, McpServerConfig>,
    /// Connecting queue: servers whose last connect failed, retried one at a
    /// time on each pass of the poll loop until they connect (moved to
    /// `managed`) or their config is removed/changed/disabled (dropped).
    pub(super) pending: HashMap<String, McpServerConfig>,
}

pub(super) fn file_mtime(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Reconcile connected MCP servers against the on-disk config.
///
/// Connects newly-added or changed enabled servers, and disconnects servers
/// that were removed, disabled, or changed. Only servers previously connected
/// by this function (tracked in `watch.managed`) are eligible for
/// disconnection — ACP-session servers are left untouched. An mtime early-out
/// skips the config reload when neither file has changed; retrying the
/// connecting queue is the caller's job (see `start_mcp_config_polling`'s
/// loop and [`retry_pending_mcp_servers`]).
pub(super) async fn reconcile_mcp_config(
    manager: &Arc<dyn McpClientProvider + Send + Sync>,
    watch: &mut McpConfigWatch,
) {
    let project_path = McpServersConfig::project_config_path().ok();
    let global_path = McpServersConfig::global_config_path();
    let project_mtime = project_path.as_deref().and_then(file_mtime);
    let global_mtime = file_mtime(&global_path);

    if watch.loaded && watch.project_mtime == project_mtime && watch.global_mtime == global_mtime {
        return;
    }

    let desired = match McpServersConfig::load_all() {
        Ok(servers) => servers,
        Err(e) => {
            warn!("Failed to load MCP config for reconcile: {}", e);
            return;
        }
    };

    apply_mcp_reconcile(manager, watch, desired.into_iter().map(|e| e.config).collect()).await;

    watch.loaded = true;
    watch.project_mtime = project_mtime;
    watch.global_mtime = global_mtime;
}

/// Connect one MCP server via the transport its config names, abandoning
/// the attempt after [`MCP_CONNECT_TIMEOUT`] — a hung server must not stall
/// the connecting queue's sequential pass for the other queued servers.
pub(super) async fn connect_mcp_server(
    manager: &Arc<dyn McpClientProvider + Send + Sync>,
    config: &McpServerConfig,
) -> Result<(), drift_tools::McpError> {
    let name = config.name.clone();
    let connect = match config.transport {
        McpTransport::Http => {
            let url = config.url.clone().unwrap_or_default();
            manager.connect_http(name.clone(), url, config.auth_header.clone())
        }
        McpTransport::Stdio => {
            manager.connect_stdio(name.clone(), config.command.clone(), config.args.clone())
        }
    };
    match tokio::time::timeout(MCP_CONNECT_TIMEOUT, connect).await {
        Ok(result) => result,
        Err(_) => Err(drift_tools::McpError::ClientError(format!(
            "connect to '{name}' timed out after {}s",
            MCP_CONNECT_TIMEOUT.as_secs()
        ))),
    }
}

/// Apply a desired set of MCP server configs against the currently-managed
/// set, connecting new/changed servers and disconnecting removed/disabled/
/// changed ones. Pure of filesystem IO so it can be tested directly.
///
/// A server whose connect fails is pushed onto the connecting queue
/// (`watch.pending`) and retried every tick by [`retry_pending_mcp_servers`];
/// it leaves the queue when a retry succeeds (moved to `watch.managed`) or
/// when a later config removes, disables, or changes it.
pub(super) async fn apply_mcp_reconcile(
    manager: &Arc<dyn McpClientProvider + Send + Sync>,
    watch: &mut McpConfigWatch,
    desired_configs: Vec<McpServerConfig>,
) {
    let mut desired_map: HashMap<String, McpServerConfig> = HashMap::new();
    for config in desired_configs {
        if config.enabled {
            desired_map.insert(config.name.clone(), config);
        }
    }

    let to_remove: Vec<String> = watch
        .managed
        .iter()
        .filter(|(name, prev)| desired_map.get(*name).map(|cur| cur != *prev).unwrap_or(true))
        .map(|(name, _)| name.clone())
        .collect();
    for name in &to_remove {
        match manager.disconnect(name.clone()).await {
            Ok(()) => info!("Disconnected MCP server '{}' (config change)", name),
            Err(drift_tools::McpError::ServerNotFound(_)) => {}
            Err(e) => warn!("Failed to disconnect MCP server '{}': {}", name, e),
        }
        watch.managed.remove(name);
    }

    // Purge queue entries whose config disappeared or changed: the connect
    // loop below re-queues them under the new config if still desired.
    watch
        .pending
        .retain(|name, prev| desired_map.get(name).map(|cur| cur == prev).unwrap_or(false));

    for (name, config) in &desired_map {
        if watch.managed.get(name) == Some(config) {
            continue;
        }
        match connect_mcp_server(manager, config).await {
            Ok(()) => {
                info!("Connected MCP server '{}' from config", name);
                watch.managed.insert(name.clone(), config.clone());
                watch.pending.remove(name);
            }
            Err(drift_tools::McpError::DuplicateServer(_)) => {
                // Connected outside this poller (e.g. by an ACP session):
                // track as managed, no retry needed.
                watch.managed.insert(name.clone(), config.clone());
                watch.pending.remove(name);
            }
            Err(e) => {
                warn!("Failed to connect MCP server '{}': {} (queued for retry)", name, e);
                watch.pending.insert(name.clone(), config.clone());
            }
        }
    }
}

/// Retry every server in the connecting queue (`watch.pending`): a
/// successful connect moves the entry to `watch.managed` (removing it from
/// the queue); a failure leaves it queued for the next tick. No-op when the
/// queue is empty, so a steady state costs nothing per tick.
pub(super) async fn retry_pending_mcp_servers(
    manager: &Arc<dyn McpClientProvider + Send + Sync>,
    watch: &mut McpConfigWatch,
) {
    if watch.pending.is_empty() {
        return;
    }
    let queued: Vec<McpServerConfig> = watch.pending.values().cloned().collect();
    for config in queued {
        match connect_mcp_server(manager, &config).await {
            Ok(()) => {
                info!("Connected MCP server '{}' from config (retry)", config.name);
                watch.managed.insert(config.name.clone(), config.clone());
                watch.pending.remove(&config.name);
            }
            Err(drift_tools::McpError::DuplicateServer(_)) => {
                watch.managed.insert(config.name.clone(), config.clone());
                watch.pending.remove(&config.name);
            }
            Err(_) => {}
        }
    }
}

impl AcpServer {
    /// Connects the MCP servers supplied in an ACP `session/new` request into
    /// the shared client manager. Stdio and HTTP transports are supported;
    /// other transports and connection failures are logged and skipped so a
    /// bad server entry never fails session creation. A server whose name is
    /// already connected is left as-is.
    pub(super) async fn connect_acp_mcp_servers(state: &ServerState, servers: &[McpServer]) {
        for server in servers {
            let result = match server {
                McpServer::Stdio(s) => {
                    state
                        .mcp_client_manager
                        .connect_stdio(
                            s.name.clone(),
                            s.command.to_string_lossy().to_string(),
                            s.args.clone(),
                        )
                        .await
                }
                McpServer::Http(h) => {
                    let auth_header = h
                        .headers
                        .iter()
                        .find(|hdr| hdr.name.eq_ignore_ascii_case("authorization"))
                        .map(|hdr| hdr.value.clone());
                    state
                        .mcp_client_manager
                        .connect_http(h.name.clone(), h.url.clone(), auth_header)
                        .await
                }
                other => {
                    warn!("Skipping ACP MCP server with unsupported transport: {:?}", other);
                    continue;
                }
            };
            match result {
                Ok(()) => info!("Connected ACP-provided MCP server"),
                Err(drift_tools::McpError::DuplicateServer(name)) => {
                    info!("ACP MCP server '{}' already connected; reusing", name);
                }
                Err(e) => warn!("Failed to connect ACP-provided MCP server: {}", e),
            }
        }
    }

    /// Connect MCP servers from config and start a background loop that
    /// reconciles connected servers whenever the config files change and
    /// retries servers whose connect failed.
    ///
    /// Performs one synchronous reconcile (the startup connect) before
    /// spawning the loop, so configured servers are available by the time
    /// this returns. Each pass through the loop: reload the config when a
    /// file's mtime changed (cheap `stat` otherwise), then work the
    /// connecting queue strictly one server at a time — no concurrent
    /// retries — with each connect bounded by [`MCP_CONNECT_TIMEOUT`]. After
    /// every pass (including when the queue is empty) the loop pauses for
    /// [`MCP_QUEUE_PAUSE`] before the next one.
    pub async fn start_mcp_config_polling(&self) {
        let manager = Arc::clone(&self.state.mcp_client_manager);
        let mut watch = McpConfigWatch::default();
        reconcile_mcp_config(&manager, &mut watch).await;
        tokio::spawn(async move {
            loop {
                reconcile_mcp_config(&manager, &mut watch).await;
                retry_pending_mcp_servers(&manager, &mut watch).await;
                tokio::time::sleep(MCP_QUEUE_PAUSE).await;
            }
        });
    }
}
