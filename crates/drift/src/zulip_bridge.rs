//! Background runner for the `drift-zulip` bridge.
//!
//! Automatically started when `zulip:` is present in `~/.drift/config.yaml`
//! (unless `enabled: false` is explicitly set).
//!
//! Connects to [`AcpServer::agent_component`] over an in-memory
//! [`tokio::io::duplex`] stream so Zulip is a first-class ACP channel with the
//! exact same agent loop, tool execution, plans, memory, and streaming updates
//! as `drift-web` — zero WebSocket loopback, zero `acp_url`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::{ByteStreams, ConnectTo};
use drift_core::SessionId;
use drift_core::persistence::project_name_for_cwd;
use drift_zulip::{
    BridgeAccount, BridgeAction, RoutedMessage, SessionSummary, ZulipBridge, ZulipClientError,
    ZulipConfig, format_approval_prompt, format_session_list, format_tool_call,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tracing::{info, warn};

use crate::acp_server::{AcpServer, ConnectionEpoch, ConnectionMeta, ServerState};

enum AcpInEvent {
    Line(String),
    Closed,
}

enum PendingRequest {
    Initialize,
    LoadSession { session_id: String, title: String, cwd: String },
    CloseSession { session_id: String },
    NewSession { cwd: String },
    Prompt { session_id: String },
}

struct PendingPermission {
    rpc_id: Value,
    options: Vec<(String, String)>, // (optionId, label)
}

/// Spawn the Zulip bridge loop as a background Tokio task connected directly to
/// a full [`AcpServer::agent_component`] instance via in-memory duplex streams.
pub fn spawn_zulip_bridge(config: ZulipConfig, state: ServerState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(e) = config.validate() {
            warn!("drift-zulip: invalid config, bridge not started: {e}");
            return;
        }
        info!(
            stream = %config.stream,
            control_topic = %config.control_topic,
            max_requests_per_min = config.max_requests_per_min,
            "drift-zulip: starting integrated full-agent bridge"
        );

        let template = ZulipBridge::new(config);
        let mut accounts = HashMap::new();
        let mut workers = tokio::task::JoinSet::new();
        let mut queue: Option<(String, i64)> = None;
        loop {
            let (queue_id, last_event_id) = match queue.take() {
                Some(q) => q,
                None => match template.register_event_queue().await {
                    Ok(queue) => queue,
                    Err(ZulipClientError::RateLimited { retry_after }) => {
                        warn!(?retry_after, "drift-zulip: rate limited registering queue");
                        tokio::time::sleep(retry_after).await;
                        continue;
                    }
                    Err(e) => {
                        warn!("drift-zulip: failed to register event queue: {e}");
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        continue;
                    }
                },
            };

            match template.poll_events(&queue_id, last_event_id).await {
                Ok((next_id, messages)) => {
                    while let Some(result) = workers.try_join_next() {
                        if let Err(err) = result {
                            warn!("drift-zulip: account worker failed: {err}");
                        }
                    }
                    for msg in messages {
                        let Some((owner, routed)) = template.route_message(&msg) else { continue };
                        let tx = accounts.entry(owner.clone()).or_insert_with(|| {
                            let (tx, rx) = mpsc::channel(128);
                            spawn_account(
                                &mut workers,
                                state.clone(),
                                template.for_account(),
                                owner.clone(),
                                rx,
                            );
                            tx
                        });
                        if tx.send(routed).await.is_err() {
                            accounts.remove(&owner);
                        }
                    }
                    queue = Some((queue_id, next_id));
                }
                Err(ZulipClientError::BadEventQueueId) => {
                    warn!("drift-zulip: event queue expired; re-registering");
                    queue = None;
                }
                Err(ZulipClientError::RateLimited { retry_after }) => {
                    warn!(?retry_after, "drift-zulip: rate limited polling events");
                    queue = Some((queue_id, last_event_id));
                    tokio::time::sleep(retry_after).await;
                }
                Err(e) => {
                    warn!("drift-zulip: zulip poll error: {e}");
                    queue = Some((queue_id, last_event_id));
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
    })
}

fn spawn_account(
    workers: &mut tokio::task::JoinSet<()>,
    state: ServerState,
    mut bridge: ZulipBridge,
    owner: BridgeAccount,
    mut msg_rx: mpsc::Receiver<RoutedMessage>,
) {
    workers.spawn(async move {
        // 1. Connect an in-memory duplex stream to the real ACP agent component.
        let (server_io, client_io) = tokio::io::duplex(512 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);

        let epoch: ConnectionEpoch = Arc::new(match owner {
            BridgeAccount::User(user) => ConnectionMeta::new(Some(user)),
            BridgeAccount::TrustedLocal => ConnectionMeta::new_trusted_local(),
        });
        let agent_epoch = epoch.clone();
        let agent_state = state.clone();
        let agent_task = tokio::spawn(async move {
            let res = AcpServer::agent_component(agent_state, agent_epoch)
                .connect_to(ByteStreams::new(server_write.compat_write(), server_read.compat()))
                .await;
            if let Err(e) = res {
                warn!("drift-zulip: ACP agent component exited with error: {e}");
            }
        });

        let (acp_tx, mut acp_rx) = mpsc::channel::<AcpInEvent>(256);
        let acp_reader_task = tokio::spawn(async move {
            let mut lines = BufReader::new(client_read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if acp_tx.send(AcpInEvent::Line(line)).await.is_err() {
                    break;
                }
            }
            let _ = acp_tx.send(AcpInEvent::Closed).await;
        });

        let mut next_rpc_id: u64 = 1;
        let mut pending: HashMap<u64, PendingRequest> = HashMap::new();
        let mut pending_permissions: HashMap<String, PendingPermission> = HashMap::new();
        let mut agent_turn_started: HashSet<String> = HashSet::new();

        // Send ACP initialize handshake immediately.
        let init_id = next_rpc_id;
        next_rpc_id += 1;
        pending.insert(init_id, PendingRequest::Initialize);
        let _ = send_rpc(
            &mut client_write,
            json!({
                "jsonrpc": "2.0",
                "id": init_id,
                "method": "initialize",
                "params": {
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {
                        "name": "drift-zulip",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
        )
        .await;


        let mut flush_tick = tokio::time::interval(Duration::from_millis(500));

        loop {
            tokio::select! {
                _ = flush_tick.tick() => {
                    bridge.flush(false).await;
                }
                maybe_acp = acp_rx.recv() => {
                    let Some(ev) = maybe_acp else {
                        break;
                    };
                    match ev {
                        AcpInEvent::Closed => {
                            warn!("drift-zulip: ACP duplex stream closed");
                            break;
                        }
                        AcpInEvent::Line(line) => {
                            let Ok(val) = serde_json::from_str::<Value>(&line) else {
                                continue;
                            };
                            handle_acp_message(
                                val,
                                &mut pending,
                                &mut pending_permissions,
                                &mut agent_turn_started,
                                &mut bridge,
                                &mut client_write,
                            ).await;
                        }
                    }
                }
                maybe_msg = msg_rx.recv() => {
                    let Some(msg) = maybe_msg else {
                        break;
                    };
                    let sessions = match &msg {
                        RoutedMessage::Control(drift_zulip::ControlCommand::ListRecent { .. }) => Vec::new(),
                        _ => list_sessions(&state, &epoch).await,
                    };
                    let action = bridge.handle_routed(msg, &sessions).await;
                    match action {
                        BridgeAction::None => {}
                        BridgeAction::ListRecent { dir } => {
                            let saved = match state.session_manager.list_session_summaries().await {
                                Ok(entries) => entries,
                                Err(err) => {
                                    warn!("drift-zulip: failed to list saved sessions: {err}");
                                    bridge.reply_control("Could not list recent sessions. Please retry.").await;
                                    continue;
                                }
                            };
                            let active = state.session_manager.list_active_session_entries().await;
                            let body = recent_sessions(active.into_iter().chain(saved), dir.as_deref(),
                                |id| state.connections.permits(id, &epoch));
                            bridge.reply_control(&body).await;
                        }
                        BridgeAction::ListSessionsInDir { dir } => {
                            let rows = list_persisted_sessions_in_dir(&dir, &bridge, &state, &epoch);
                            let body = format!("Sessions in `{dir}`:\n\n{}", format_session_list(&rows));
                            bridge.reply_control(&body).await;
                        }
                        BridgeAction::OpenSession { session_id } => {
                            if !state.connections.permits(&session_id, &epoch) {
                                bridge.reply_control("Session not found or not accessible.").await;
                                continue;
                            }
                            let cwd = find_session_cwd(&state, &session_id)
                                .await
                                .unwrap_or_else(|| {
                                    std::env::current_dir()
                                        .map(|p| p.display().to_string())
                                        .unwrap_or_else(|_| "/".to_string())
                                });
                            let rpc_id = next_rpc_id;
                            next_rpc_id += 1;
                            pending.insert(
                                rpc_id,
                                PendingRequest::LoadSession {
                                    cwd: cwd.clone(),
                                    title: sessions.iter().find(|s| s.id == session_id).map(|s| s.title.clone()).unwrap_or_else(|| "Untitled".into()),
                                    session_id: session_id.clone(),
                                },
                            );
                            info!(session_id = %session_id, cwd = %cwd, "drift-zulip: sending ACP session/load");
                            let _ = send_rpc(
                                &mut client_write,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": rpc_id,
                                    "method": "session/load",
                                    "params": {
                                        "sessionId": session_id,
                                        "_meta":{"cc.leafai/replayBeforeResponse":true},
                                        "cwd": cwd,
                                        "mcpServers": []
                                    }
                                }),
                            )
                            .await;
                        }
                        BridgeAction::NewSession { cwd, provider } => {
                            let rpc_id = next_rpc_id;
                            next_rpc_id += 1;
                            pending.insert(
                                rpc_id,
                                PendingRequest::NewSession { cwd: cwd.clone() },
                            );
                            info!(cwd = %cwd, provider = ?provider, "drift-zulip: sending ACP session/new");
                            let mut params = json!({
                                "cwd": cwd,
                                "mcpServers": []
                            });
                            if let Some(p) = provider {
                                params["_meta"] = json!({ "provider": p });
                            }
                            let _ = send_rpc(
                                &mut client_write,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": rpc_id,
                                    "method": "session/new",
                                    "params": params
                                }),
                            )
                            .await;
                        }
                        BridgeAction::SessionInput { session_id, content } => {
                            if !state.connections.permits(&session_id, &epoch) {
                                continue;
                            }
                            if let Some(perm) = pending_permissions.remove(&session_id) {
                                let trimmed = content.trim();
                                let chosen = trimmed
                                    .parse::<usize>()
                                    .ok()
                                    .and_then(|idx| idx.checked_sub(1))
                                    .and_then(|idx| perm.options.get(idx))
                                    .or_else(|| {
                                        let lower = trimmed.to_lowercase();
                                        perm.options
                                            .iter()
                                            .find(|(_, label)| label.to_lowercase() == lower)
                                    });
                                let Some((option_id, chosen_label)) = chosen.cloned() else {
                                    pending_permissions.insert(session_id, perm);
                                    bridge.reply_control("Please select a listed approval option.").await;
                                    continue;
                                };
                                info!(
                                    session_id = %session_id,
                                    option_id = %option_id,
                                    label = %chosen_label,
                                    "drift-zulip: answering session/request_permission"
                                );
                                let _ = send_rpc(
                                    &mut client_write,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": perm.rpc_id,
                                        "result": {
                                            "outcome": {
                                                "outcome": "selected",
                                                "optionId": option_id
                                            }
                                        }
                                    }),
                                )
                                .await;
                                continue;
                            }
                            let rpc_id = next_rpc_id;
                            next_rpc_id += 1;
                            pending.insert(
                                rpc_id,
                                PendingRequest::Prompt {
                                    session_id: session_id.clone(),
                                },
                            );
                            info!(
                                session_id = %session_id,
                                len = content.len(),
                                "drift-zulip: sending ACP session/prompt"
                            );
                            let _ = send_rpc(
                                &mut client_write,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": rpc_id,
                                    "method": "session/prompt",
                                    "params": {
                                        "sessionId": session_id,
                                        "prompt": [
                                            { "type": "text", "text": content }
                                        ]
                                    }
                                }),
                            )
                            .await;
                        }
                        BridgeAction::CloseSession { session_id } => {
                            let id = next_rpc_id;
                            next_rpc_id += 1;
                            pending.insert(id, PendingRequest::CloseSession {
                                session_id: session_id.clone(),
                            });
                            let _ = send_rpc(&mut client_write, json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "method": "session/close",
                                "params": {"sessionId": session_id}
                            })).await;
                        }
                        BridgeAction::CancelSession { session_id } => {
                            info!(session_id = %session_id, "drift-zulip: sending ACP session/cancel");
                            let _ = send_rpc(
                                &mut client_write,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/cancel",
                                    "params": {
                                        "sessionId": session_id
                                    }
                                }),
                            )
                            .await;
                        }
                    }
                    bridge.flush(false).await;
                }
            }
        }

        AcpServer::remove_connections_for_epoch(&state, &epoch).await;
        acp_reader_task.abort();
        agent_task.abort();
    });
}

async fn send_rpc(
    writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    msg: Value,
) -> std::io::Result<()> {
    let mut line = serde_json::to_string(&msg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

async fn handle_acp_message(
    val: Value,
    pending: &mut HashMap<u64, PendingRequest>,
    pending_permissions: &mut HashMap<String, PendingPermission>,
    agent_turn_started: &mut HashSet<String>,
    bridge: &mut ZulipBridge,
    client_write: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
) {
    // Server -> client notification (no "id")
    if let Some(method) = val.get("method").and_then(Value::as_str) {
        if val.get("id").is_none() {
            if method == "session/update" {
                let sid = val.pointer("/params/sessionId").and_then(Value::as_str);
                let is_loading = sid.is_some_and(|s| {
                    pending.values().any(|p| matches!(p, PendingRequest::LoadSession { session_id, .. } if session_id == s))
                });
                if !is_loading {
                    handle_session_update(&val, agent_turn_started, bridge);
                }
            }
            return;
        }

        // Server -> client request (has "id" and "method"), e.g. session/request_permission
        let req_id = val.get("id").cloned().unwrap_or(Value::Null);
        if method == "session/request_permission" {
            let session_id =
                val.pointer("/params/sessionId").and_then(Value::as_str).unwrap_or("").to_string();
            let title = val
                .pointer("/params/toolCall/title")
                .and_then(Value::as_str)
                .unwrap_or("Action required");
            let options: Vec<(String, String)> = val
                .pointer("/params/options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|o| {
                            let id = o.get("optionId").and_then(Value::as_str)?.to_string();
                            let label =
                                o.get("name").and_then(Value::as_str).unwrap_or(&id).to_string();
                            Some((id, label))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if !session_id.is_empty() && !options.is_empty() {
                let labels: Vec<String> = options.iter().map(|(_, l)| l.clone()).collect();
                let prompt_text = format_approval_prompt(title, &labels);
                bridge.flush(true).await;
                bridge.end_session_turn(&session_id);
                agent_turn_started.remove(&session_id);
                bridge.push_session_chunk(&session_id, &format!("\n❓ {prompt_text}"));
                bridge.flush(true).await;
                bridge.end_session_turn(&session_id);
                pending_permissions
                    .insert(session_id, PendingPermission { rpc_id: req_id, options });
            } else {
                let _ = send_rpc(
                    client_write,
                    json!({
                        "jsonrpc":"2.0", "id": req_id, "result":{"outcome":{"outcome":"cancelled"}}
                    }),
                )
                .await;
            }
        } else {
            let _ = send_rpc(
                client_write,
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {
                        "code": -32601,
                        "message": format!("unsupported client method: {method}")
                    }
                }),
            )
            .await;
        }
        return;
    }

    // Response to a client -> server request
    let Some(id) = val.get("id").and_then(Value::as_u64) else {
        return;
    };
    let Some(req) = pending.remove(&id) else {
        return;
    };
    if let Some(err) = val.get("error") {
        let msg = err.get("message").and_then(Value::as_str).unwrap_or("unknown ACP error");
        warn!(rpc_id = id, "drift-zulip: ACP error response: {msg}");
        match req {
            PendingRequest::Prompt { session_id } => {
                bridge.push_session_chunk(&session_id, &format!("\n\nError: {msg}"));
                bridge.flush(true).await;
                bridge.end_session_turn(&session_id);
                agent_turn_started.remove(&session_id);
            }
            PendingRequest::CloseSession { session_id } => {
                bridge.reply_control(&format!("Failed to close `{session_id}`: {msg}")).await;
            }
            PendingRequest::LoadSession { session_id, .. } => {
                bridge.reply_control(&format!("Failed to load `{session_id}`: {msg}")).await;
            }
            PendingRequest::NewSession { cwd } => {
                bridge.reply_control(&format!("Failed to create session in `{cwd}`: {msg}")).await;
            }
            PendingRequest::Initialize => {}
        }
        return;
    }

    match req {
        PendingRequest::Initialize => {
            info!("drift-zulip: ACP initialize handshake complete");
        }
        PendingRequest::CloseSession { session_id } => {
            pending_permissions.remove(&session_id);
            agent_turn_started.remove(&session_id);
            bridge.mark_closed(&session_id);
            bridge.reply_control(&format!("Closed `{session_id}`.")).await;
        }
        PendingRequest::LoadSession { session_id, title, cwd } => {
            bridge.mark_opened(&session_id, &title, Some(&cwd)).await;
            bridge.reply_control(&format!("Opened `{session_id}` → topic `{session_id}`.")).await;
            info!(session_id = %session_id, "drift-zulip: ACP session/load complete");
        }
        PendingRequest::NewSession { cwd } => {
            if let Some(session_id) =
                val.pointer("/result/sessionId").and_then(Value::as_str).map(str::to_string)
            {
                let name = PathBuf::from(&cwd)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("zulip-session")
                    .to_string();
                bridge.mark_opened(&session_id, &name, Some(&cwd)).await;
                bridge
                    .reply_control(&format!(
                        "Created and opened `{session_id}` in `{cwd}` → topic `{session_id}`."
                    ))
                    .await;
            }
        }
        PendingRequest::Prompt { session_id } => {
            let stop_reason =
                val.pointer("/result/stopReason").and_then(Value::as_str).unwrap_or("end_turn");
            info!(session_id = %session_id, stop_reason = %stop_reason, "drift-zulip: ACP prompt complete");
            bridge.flush(true).await;
            bridge.end_session_turn(&session_id);
            agent_turn_started.remove(&session_id);
        }
    }
}

fn handle_session_update(
    val: &Value,
    agent_turn_started: &mut HashSet<String>,
    bridge: &mut ZulipBridge,
) {
    let Some(session_id) = val.pointer("/params/sessionId").and_then(Value::as_str) else {
        return;
    };
    let Some(update) = val.pointer("/params/update") else {
        return;
    };
    let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
    match kind {
        "agent_message_chunk" => {
            if update.pointer("/content/type").and_then(Value::as_str) == Some("text")
                && let Some(text) = update.pointer("/content/text").and_then(Value::as_str)
                && !text.is_empty()
            {
                if agent_turn_started.insert(session_id.to_string()) {
                    bridge.push_session_chunk(session_id, "🤖 ");
                }
                bridge.push_session_chunk(session_id, text);
            }
        }
        "user_message_chunk" => {
            if update.pointer("/content/type").and_then(Value::as_str) == Some("text")
                && let Some(text) = update.pointer("/content/text").and_then(Value::as_str)
                && !text.is_empty()
            {
                bridge.push_session_chunk(session_id, &format!("\n🧑 {text}\n"));
            }
        }
        "tool_call" => {
            let title = update.get("title").and_then(Value::as_str).unwrap_or("tool");
            let status = update.get("status").and_then(Value::as_str).unwrap_or("in_progress");
            bridge.push_session_chunk(session_id, &format_tool_call(title, status));
        }
        "tool_call_update" => {
            if let Some(status) = update.get("status").and_then(Value::as_str)
                && matches!(status, "completed" | "failed" | "error")
            {
                let title = update.get("title").and_then(Value::as_str).unwrap_or("tool");
                bridge.push_session_chunk(session_id, &format_tool_call(title, status));
            }
        }
        _ => {}
    }
}

async fn find_session_cwd(state: &ServerState, session_id: &str) -> Option<String> {
    let sid = SessionId(session_id.to_string());
    if let Ok(s) = state.session_manager.session_brief(&sid).await
        && let Some(cwd) = s.cwd
    {
        return Some(cwd.display().to_string());
    }
    let home = dirs::home_dir()?;
    let sessions_root = home.join(".drift").join("sessions");
    let entries = std::fs::read_dir(&sessions_root).ok()?;
    for project_entry in entries.flatten() {
        let meta_path = project_entry.path().join(session_id).join("metadata.json");
        if let Ok(raw) = std::fs::read_to_string(&meta_path)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(cwd) = val.get("cwd").and_then(Value::as_str)
            && !cwd.trim().is_empty()
        {
            return Some(cwd.to_string());
        }
    }
    None
}

async fn list_sessions(state: &ServerState, epoch: &ConnectionEpoch) -> Vec<SessionSummary> {
    let sessions = state.session_manager.list_sessions().await;
    let mut rows: Vec<(std::time::SystemTime, SessionSummary)> = Vec::with_capacity(sessions.len());
    let home = dirs::home_dir();
    for s in sessions {
        if !state.connections.permits(&s.id.0, epoch) {
            continue;
        }
        let message_count = state.session_manager.message_count(&s.id).await.unwrap_or(0);
        let updated_time = home
            .as_ref()
            .zip(s.cwd.as_ref())
            .and_then(|(h, cwd)| {
                let project = project_name_for_cwd(cwd);
                let dir = h.join(".drift").join("sessions").join(project).join(&s.id.0);
                std::fs::metadata(dir.join("messages.json"))
                    .and_then(|m| m.modified())
                    .or_else(|_| {
                        std::fs::metadata(dir.join("metadata.json")).and_then(|m| m.modified())
                    })
                    .ok()
            })
            .unwrap_or_else(|| {
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(s.created_at)
            });
        let updated_at = if updated_time == std::time::UNIX_EPOCH {
            None
        } else {
            Some(
                chrono::DateTime::<chrono::Utc>::from(updated_time)
                    .format("%Y-%m-%d %H:%M")
                    .to_string(),
            )
        };
        rows.push((
            updated_time,
            SessionSummary {
                id: s.id.0,
                title: if s.name.trim().is_empty() { "Untitled".to_string() } else { s.name },
                cwd: s.cwd.map(|p| p.display().to_string()),
                message_count,
                updated_at,
                busy: false,
                piped: false,
            },
        ));
    }
    rows.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.message_count.cmp(&a.1.message_count))
            .then_with(|| b.1.id.cmp(&a.1.id))
    });
    rows.into_iter().map(|(_, s)| s).collect()
}

fn list_persisted_sessions_in_dir(
    dir: &str,
    bridge: &ZulipBridge,
    state: &ServerState,
    epoch: &ConnectionEpoch,
) -> Vec<SessionSummary> {
    let normalized = dir.trim_end_matches('/');
    let path = PathBuf::from(if normalized.is_empty() { "/" } else { normalized });
    let project_name = project_name_for_cwd(&path);
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let sessions_dir = home.join(".drift").join("sessions").join(&project_name);
    let Ok(entries) = std::fs::read_dir(&sessions_dir) else {
        return Vec::new();
    };

    let mut rows: Vec<(std::time::SystemTime, SessionSummary)> = Vec::new();
    for entry in entries.flatten() {
        let entry_path = entry.path();
        if !entry_path.is_dir() {
            continue;
        }
        let Some(id) = entry_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if id == "delegations" || !state.connections.permits(id, epoch) {
            continue;
        }

        let mut title = String::new();
        let meta_path = entry_path.join("metadata.json");
        if let Ok(raw) = std::fs::read_to_string(&meta_path)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(name) = val.get("name").and_then(|v| v.as_str())
        {
            title = name.to_string();
        }
        if title.trim().is_empty() {
            title = "Untitled".to_string();
        }

        let messages_path = entry_path.join("messages.json");
        let message_count = std::fs::read_to_string(&messages_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|v| v.as_array().map(|a| a.len()))
            .unwrap_or(0);

        let updated_time = std::fs::metadata(&messages_path)
            .and_then(|m| m.modified())
            .or_else(|_| std::fs::metadata(&meta_path).and_then(|m| m.modified()))
            .or_else(|_| std::fs::metadata(&entry_path).and_then(|m| m.modified()))
            .unwrap_or(std::time::UNIX_EPOCH);
        let updated_at = if updated_time == std::time::UNIX_EPOCH {
            None
        } else {
            Some(
                chrono::DateTime::<chrono::Utc>::from(updated_time)
                    .format("%Y-%m-%d %H:%M")
                    .to_string(),
            )
        };

        rows.push((
            updated_time,
            SessionSummary {
                id: id.to_string(),
                title,
                cwd: Some(dir.to_string()),
                message_count,
                updated_at,
                busy: false,
                piped: bridge.is_piped(id),
            },
        ));
    }

    rows.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.message_count.cmp(&a.1.message_count))
            .then_with(|| b.1.id.cmp(&a.1.id))
    });
    rows.into_iter().map(|(_, s)| s).collect()
}

/// Read only session summaries. Loading every transcript to compute message
/// counts would stall the bridge on accounts with large histories.
fn recent_sessions(
    entries: impl IntoIterator<Item = drift_core::SessionListEntry>,
    dir: Option<&str>,
    permits: impl Fn(&str) -> bool,
) -> String {
    use std::fmt::Write;
    use std::path::Path;

    let mut rows = Vec::new();
    for entry in entries {
        let meta = entry.metadata;
        if !permits(&meta.id) {
            continue;
        }
        if let Some(dir) = dir {
            let path = Path::new(dir);
            let matches = match meta.cwd.as_deref() {
                Some(cwd) => Path::new(cwd) == path,
                None => meta.project_name == project_name_for_cwd(path),
            };
            if !matches {
                continue;
            }
        }
        let updated = entry.last_activity_at.or_else(|| meta.created_at.parse().ok());
        rows.push((updated, meta));
    }
    // A loaded session can also have a saved copy. Keep the newest timestamp.
    rows.sort_by(|(ta, a), (tb, b)| tb.cmp(ta).then_with(|| a.id.cmp(&b.id)));
    let mut seen = HashSet::new();
    let mut out = String::new();
    for (time, meta) in rows.into_iter().filter(|(_, m)| seen.insert(m.id.clone())).take(10) {
        if out.is_empty() {
            out.push_str("| Session ID | Title | Folder | Updated (UTC) |\n|---|---|---|---|\n");
        }
        let time =
            time.map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_else(|| "-".into());
        let title = if meta.name.trim().is_empty() { "Untitled" } else { meta.name.trim() };
        let folder = meta.cwd.as_deref().or(dir).unwrap_or("-");
        writeln!(
            out,
            "| `{}` | {} | `{}` | {} |",
            meta.id,
            recent_cell(title),
            recent_cell(folder),
            time
        )
        .unwrap();
    }
    if out.is_empty() { "No sessions found.".into() } else { out }
}

fn recent_cell(value: &str) -> String {
    let mut text = value
        .chars()
        .take(100)
        .collect::<String>()
        .replace(['\r', '\n', '`'], " ")
        .replace('|', "\\|");
    if value.chars().nth(100).is_some() {
        text.push('…');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use drift_core::{SessionListEntry, SessionMetadata, SessionStatus};

    fn entry(id: &str, cwd: &str, minute: u32) -> SessionListEntry {
        SessionListEntry {
            metadata: SessionMetadata {
                id: id.into(),
                name: "Test | session".into(),
                created_at: format!("2026-12-12T12:{minute:02}:00Z"),
                project_name: project_name_for_cwd(std::path::Path::new(cwd)),
                cwd: Some(cwd.into()),
                model: None,
                status: SessionStatus::Active,
                mode: None,
                config: HashMap::new(),
                project_id: None,
                owner: None,
            },
            message_count: 0,
            last_activity_at: None,
            last_user_message_at: None,
        }
    }

    #[tokio::test]
    async fn recent_combines_saved_and_active_sessions_without_restoring_them() {
        let home = tempfile::tempdir().unwrap();
        let manager =
            drift_core::SessionManager::with_persistence(home.path().into(), "test".into());
        let first = home.path().join("first project");
        let second = home.path().join("second");
        let saved = manager.create_session_for_cwd("Saved".into(), first.clone()).await;
        manager.close_session(&saved.id).await.unwrap();
        let live = manager.create_session_for_cwd("Live".into(), second).await;
        let mut entries = manager.list_session_summaries().await.unwrap();
        entries.extend(manager.list_active_session_entries().await);
        let all = recent_sessions(entries.clone(), None, |_| true);
        assert!(all.contains(&saved.id.0));
        assert_eq!(all.matches(&live.id.0).count(), 1);
        let scoped = recent_sessions(entries, first.to_str(), |_| true);
        assert!(scoped.contains(&saved.id.0));
        assert!(!scoped.contains(&live.id.0));
        assert!(!manager.session_exists(&saved.id).await);
    }

    #[test]
    fn recent_filters_and_deduplicates_before_limiting() {
        let mut rows: Vec<_> = (0..12).map(|i| entry(&format!("s{i}"), "/my project", i)).collect();
        rows.push(entry("foreign", "/my project", 20));
        rows.push(entry("other", "/another", 19));
        rows.push(entry("s10", "/my project", 18));
        let mut updated = entry("s9", "/my project", 0);
        updated.last_activity_at = Some("2026-12-12T12:17:00Z".parse().unwrap());
        rows.push(updated);
        let allowed = |id: &str| id != "foreign";
        let all = recent_sessions(rows.clone(), None, allowed);
        assert!(all.lines().nth(2).unwrap().contains("`other`"));
        assert!(!all.contains("foreign"));
        let scoped = recent_sessions(rows, Some("/my project/"), allowed);
        let ids: Vec<_> =
            scoped.lines().skip(2).map(|line| line.split('`').nth(1).unwrap()).collect();
        assert_eq!(ids, ["s10", "s9", "s11", "s8", "s7", "s6", "s5", "s4", "s3", "s2"]);
        assert!(scoped.contains("Test \\| session"));
        assert_eq!(
            recent_sessions([entry("x", "/my project/sub", 1)], Some("/my project"), allowed),
            "No sessions found."
        );
    }
}
