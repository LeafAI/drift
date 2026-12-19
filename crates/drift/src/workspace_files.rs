//! ACP extension methods for browsing the session working directory (`workspace/list_dir`)
//! and reading file contents (`workspace/read_file`) from the web UI.
//!
//! Every path is strictly confined to the session's `cwd` (or process `current_dir`
//! when the session has none) via canonicalization and prefix verification.

use std::path::{Component, Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};

use agent_client_protocol::{Dispatch, Error as AcpError, UntypedMessage};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tracing::warn;

use crate::acp_server::ServerState;

pub(crate) const WORKSPACE_LIST_DIR_METHOD: &str = "workspace/list_dir";
pub(crate) const WORKSPACE_READ_FILE_METHOD: &str = "workspace/read_file";
pub(crate) const SESSION_PLAN_METHOD: &str = "session/plan";
pub(crate) const SESSION_SCHEDULER_METHOD: &str = "session/scheduler";
pub(crate) const WORKSPACE_INVENTORY_METHOD: &str = "workspace/inventory";

const MAX_DIR_ENTRIES: usize = 1000;
const MAX_READ_BYTES: usize = 512 * 1024;
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListDirParams {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadFileParams {
    #[serde(default)]
    session_id: Option<String>,
    path: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DirEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ListDirResult {
    root: String,
    path: String,
    entries: Vec<DirEntry>,
    truncated: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadFileResult {
    path: String,
    binary: bool,
    truncated: bool,
    size: u64,
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding: Option<&'static str>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionPlanParams {
    session_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionPlanResult {
    items: Vec<drift_core::plan::PlanItem>,
}

pub(crate) async fn handle_dispatch(
    state: &ServerState,
    message: Dispatch,
    owner: Option<&str>,
) -> bool {
    let Dispatch::Request(request, responder) = message else {
        return false;
    };
    let method = request.method().to_string();
    let result = match method.as_str() {
        WORKSPACE_LIST_DIR_METHOD => handle_list_dir(state, request).await,
        WORKSPACE_READ_FILE_METHOD => handle_read_file(state, request).await,
        SESSION_PLAN_METHOD => handle_session_plan(state, request).await,
        SESSION_SCHEDULER_METHOD => handle_session_scheduler(state, request, owner).await,
        WORKSPACE_INVENTORY_METHOD => handle_workspace_inventory(state, request, owner).await,
        _ => return false,
    };
    if let Err(e) = responder.respond_with_result(result) {
        warn!("{method}: failed to send response: {e}");
    }
    true
}

async fn handle_session_plan(
    state: &ServerState,
    request: UntypedMessage,
) -> Result<serde_json::Value, AcpError> {
    let params: SessionPlanParams = serde_json::from_value(request.params().clone())
        .map_err(|e| AcpError::invalid_params().data(e.to_string()))?;
    let sid = drift_core::SessionId(params.session_id);
    let items = state
        .session_manager
        .get_plan(&sid)
        .await
        .map_err(|e| AcpError::internal_error().data(e.to_string()))?;
    serde_json::to_value(SessionPlanResult { items })
        .map_err(|e| AcpError::internal_error().data(e.to_string()))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SchedulerTimer {
    id: String,
    reason: String,
    recurring: bool,
    status: &'static str,
    next_run_at: Option<String>,
    interval_seconds: Option<f64>,
}

/// Only live schedule_wakeup registrations are timers. Completed and cancelled
/// tasks are not upcoming work; unrelated background jobs are excluded.
fn scheduler_timer_from_task(
    task: drift_core::background_task::BackgroundTaskInfo,
) -> SchedulerTimer {
    let progress = task.progress.read().unwrap_or_else(|p| p.into_inner()).clone();
    let metadata = progress.as_ref();
    let reason = metadata
        .and_then(|p| p.get("reason"))
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| task.description.clone());
    let recurring =
        metadata.and_then(|p| p.get("recurring")).and_then(|v| v.as_bool()).unwrap_or(false);
    let next_run_at =
        metadata.and_then(|p| p.get("next_run_at")).and_then(|v| v.as_str()).map(str::to_owned);
    let interval_seconds =
        metadata.and_then(|p| p.get("interval_seconds")).and_then(|v| v.as_f64());
    SchedulerTimer {
        id: task.id,
        reason,
        recurring,
        status: "running",
        next_run_at,
        interval_seconds,
    }
}

async fn handle_session_scheduler(
    state: &ServerState,
    request: UntypedMessage,
    owner: Option<&str>,
) -> Result<serde_json::Value, AcpError> {
    let params: SessionPlanParams = serde_json::from_value(request.params().clone())
        .map_err(|e| AcpError::invalid_params().data(e.to_string()))?;
    let sid = drift_core::SessionId(params.session_id);
    // Match session/list ownership, even if another user knows a session ID.
    if !state.connections.may_share(&sid.0, owner) {
        return Err(AcpError::invalid_params().data("unknown session"));
    }
    state
        .session_manager
        .get_session(&sid)
        .await
        .map_err(|_| AcpError::invalid_params().data("unknown session"))?;
    let timers: Vec<SchedulerTimer> = state
        .session_manager
        .list_background_tasks(&sid)
        .await
        .into_iter()
        .filter(|t| {
            t.kind == "schedule_wakeup" && t.status == drift_core::BackgroundTaskStatus::Running
        })
        .map(scheduler_timer_from_task)
        .collect();
    Ok(serde_json::json!({ "timers": timers }))
}

/// Never forward the raw peer connection record: `agent_conn` includes
/// capabilities today and could add private protocol state in the future.
/// This endpoint permits only the fields needed by the Web inventory.
fn public_peer_metadata(
    peer: &serde_json::Value,
    session_filter: Option<&str>,
) -> Option<serde_json::Value> {
    let key = peer.get("agent_key")?.as_str()?;
    let address = peer.get("address")?.as_str()?;
    let attached: Vec<&str> = peer
        .get("attached_sessions")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect();
    if let Some(sid) = session_filter {
        if !attached.contains(&sid) {
            return None;
        }
    }
    Some(serde_json::json!({
        "agent_key": key,
        "description": peer.get("description").and_then(serde_json::Value::as_str).unwrap_or(key),
        "address": address,
        "port": peer.get("port").and_then(serde_json::Value::as_u64).unwrap_or(0),
        "tls": peer.get("tls").and_then(serde_json::Value::as_bool).unwrap_or(false),
        "auth": peer.get("auth").and_then(serde_json::Value::as_str).unwrap_or("unknown"),
        "connected": peer.get("connected").and_then(serde_json::Value::as_bool).unwrap_or(false),
        "last_used": peer.get("last_used").and_then(serde_json::Value::as_str).unwrap_or(""),
        "attached_sessions": attached,
    }))
}

/// Read-only integration discovery for the caller's session. Never returns MCP
/// config credentials, environment variables, process commands, or skill bodies.
/// Multi-user deployments receive only their session's project-local skills and
/// MCP config: global daemon resources/peers belong to the host, not the user.
async fn handle_workspace_inventory(
    state: &ServerState,
    request: UntypedMessage,
    owner: Option<&str>,
) -> Result<serde_json::Value, AcpError> {
    let params: SessionPlanParams = serde_json::from_value(request.params().clone())
        .map_err(|_| AcpError::invalid_params().data("sessionId is required"))?;
    let sid = drift_core::SessionId(params.session_id);
    if !state.connections.may_share(&sid.0, owner) {
        return Err(AcpError::invalid_params().data("unknown session"));
    }
    let session = state
        .session_manager
        .get_session(&sid)
        .await
        .map_err(|_| AcpError::invalid_params().data("unknown session"))?;
    let cwd = session.cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let home = if owner.is_none() { dirs::home_dir() } else { None };
    let mut skills = drift_tools::plugin_content::list_local_skills(&cwd, home.as_deref())
        .into_iter()
        .map(|name| serde_json::json!({"name":name,"source":"local"}))
        .collect::<Vec<_>>();
    let mut warnings: Vec<&str> = Vec::new();
    // Installed plugin registry is shared with the entire daemon and is not
    // exposed across authenticated accounts.
    if owner.is_none() {
        let plugins = match drift_tools::plugins_config::PluginsConfig::load() {
            Ok(cfg) => cfg,
            Err(_) => {
                warnings.push("Cannot load installed plugin registry");
                drift_tools::plugins_config::PluginsConfig::default()
            }
        };
        for (plugin_name, plugin) in plugins.plugins {
            if let Some(root) = plugin.skills_dir {
                for name in drift_tools::plugin_content::skill_names(&root) {
                    skills.push(serde_json::json!({"name":name,"source":plugin_name}));
                }
            }
        }
    }
    skills.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));

    let project_config = match drift_tools::mcp_config::McpServersConfig::load_from(&cwd) {
        Ok(cfg) => cfg,
        Err(_) => {
            warnings.push("Cannot read project MCP configuration");
            drift_tools::mcp_config::McpServersConfig::default()
        }
    };
    let mut configured = project_config
        .servers
        .into_iter()
        .map(|c| (c.name.clone(), (c, "project")))
        .collect::<std::collections::BTreeMap<_, _>>();
    if owner.is_none() {
        let global = match drift_tools::mcp_config::McpServersConfig::load_from_path(
            &drift_tools::mcp_config::McpServersConfig::global_config_path(),
        ) {
            Ok(cfg) => cfg,
            Err(_) => {
                warnings.push("Cannot read global MCP configuration");
                drift_tools::mcp_config::McpServersConfig::default()
            }
        };
        for cfg in global.servers {
            configured.entry(cfg.name.clone()).or_insert((cfg, "global"));
        }
    }
    let live_tools = if owner.is_none() {
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            state.mcp_client_manager.list_tools_with_schema(),
        )
        .await
        {
            Ok(Ok(tools)) => tools,
            _ => {
                warnings.push("Cannot query connected MCP tools");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let mut tools_by_server = std::collections::BTreeMap::<String, Vec<String>>::new();
    for tool in live_tools {
        if let Some((server, tool_name)) = tool.name.split_once("__") {
            tools_by_server.entry(server.to_string()).or_default().push(tool_name.to_string());
        }
    }
    let mut mcp = Vec::new();
    for (name, (cfg, scope)) in configured {
        let tools = tools_by_server.remove(&name).unwrap_or_default();
        let transport = match cfg.transport {
            drift_tools::mcp_config::McpTransport::Http => "http",
            drift_tools::mcp_config::McpTransport::Stdio => "stdio",
        };
        mcp.push(serde_json::json!({"name":name,"scope":scope,"transport":transport,
            "enabled":cfg.enabled,"toolNames":tools,"description":cfg.description}));
    }
    for (name, tools) in tools_by_server {
        mcp.push(serde_json::json!({"name":name,"scope":"runtime","enabled":true,"transport":"unknown","toolNames":tools}));
    }
    // Authenticated users see only peer connections currently attached to
    // this authorized session, not the host's saved peers or other sessions.
    let peer_filter = owner.map(|_| sid.0.as_str());
    let peers = match crate::agent_conn::list_peers().await {
        Ok(value) => serde_json::Value::Array(
            value
                .get("peers")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|peer| public_peer_metadata(peer, peer_filter))
                .collect(),
        ),
        Err(_) => {
            warnings.push("Cannot read saved ACP peers");
            serde_json::json!([])
        }
    };
    Ok(serde_json::json!({"skills":skills,"mcpServers":mcp,"peers":peers,
        "warnings":warnings,
        "scope": if owner.is_some() { "project" } else { "host" }}))
}

async fn resolve_session_root(
    state: &ServerState,
    session_id: Option<&str>,
) -> Result<PathBuf, AcpError> {
    let session_cwd = match session_id {
        Some(sid) if !sid.trim().is_empty() => state
            .session_manager
            .get_session(&drift_core::SessionId(sid.to_string()))
            .await
            .ok()
            .and_then(|s| s.cwd),
        _ => None,
    };
    let raw = session_cwd
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    tokio::fs::canonicalize(&raw)
        .await
        .map_err(|e| AcpError::internal_error().data(format!("cannot access workspace root: {e}")))
}

fn validate_relative_path(raw: &str) -> Result<PathBuf, AcpError> {
    if raw.contains('\0') {
        return Err(AcpError::invalid_params().data("path contains null byte"));
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        return Err(AcpError::invalid_params().data("path must be relative to workspace"));
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AcpError::invalid_params().data("path escapes workspace"));
            }
        }
    }
    Ok(clean)
}

fn format_rel_components(p: &Path) -> String {
    p.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

async fn resolve_within_root(root: &Path, rel: &str) -> Result<(PathBuf, String), AcpError> {
    if rel.contains('\0') {
        return Err(AcpError::invalid_params().data("path contains null byte"));
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        if p.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(AcpError::invalid_params().data("path escapes workspace"));
        }
        let canonical = tokio::fs::canonicalize(p)
            .await
            .map_err(|e| AcpError::invalid_params().data(format!("path not found: {e}")))?;
        let rel_stripped = canonical
            .strip_prefix(root)
            .map_err(|_| AcpError::invalid_params().data("path escapes workspace"))?;
        return Ok((canonical.clone(), format_rel_components(rel_stripped)));
    }
    let clean = validate_relative_path(rel)?;
    let joined = if clean.as_os_str().is_empty() { root.to_path_buf() } else { root.join(&clean) };
    let canonical = tokio::fs::canonicalize(&joined)
        .await
        .map_err(|e| AcpError::invalid_params().data(format!("path not found: {e}")))?;
    if !canonical.starts_with(root) {
        return Err(AcpError::invalid_params().data("path escapes workspace"));
    }
    Ok((canonical, format_rel_components(&clean)))
}

fn image_mime_for_path(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        "avif" => Some("image/avif"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

async fn list_dir_inner(root: &Path, rel: &str) -> Result<ListDirResult, AcpError> {
    let (target, norm) = resolve_within_root(root, rel).await?;
    let meta = tokio::fs::metadata(&target)
        .await
        .map_err(|e| AcpError::invalid_params().data(format!("cannot stat directory: {e}")))?;
    if !meta.is_dir() {
        return Err(AcpError::invalid_params().data("target is not a directory"));
    }

    let mut rd = tokio::fs::read_dir(&target)
        .await
        .map_err(|e| AcpError::internal_error().data(format!("cannot read directory: {e}")))?;
    let mut entries = Vec::new();
    while let Some(entry) = rd
        .next_entry()
        .await
        .map_err(|e| AcpError::internal_error().data(format!("error reading directory: {e}")))?
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let (is_dir, size) = match tokio::fs::metadata(entry.path()).await {
            Ok(m) => (m.is_dir(), if m.is_file() { Some(m.len()) } else { None }),
            Err(_) => {
                let ft = entry.file_type().await.ok();
                (ft.is_some_and(|t| t.is_dir()), None)
            }
        };
        let rel_path = if norm.is_empty() { name.clone() } else { format!("{norm}/{name}") };
        entries.push(DirEntry { name, path: rel_path, is_dir, size });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    let truncated = entries.len() > MAX_DIR_ENTRIES;
    if truncated {
        entries.truncate(MAX_DIR_ENTRIES);
    }

    Ok(ListDirResult { root: root.to_string_lossy().into_owned(), path: norm, entries, truncated })
}

async fn read_file_inner(root: &Path, rel: &str) -> Result<ReadFileResult, AcpError> {
    if rel.trim().is_empty() {
        return Err(AcpError::invalid_params().data("file path is required"));
    }
    let (target, norm) = resolve_within_root(root, rel).await?;
    read_file_at(&target, norm).await
}

async fn read_file_at(target: &Path, norm: String) -> Result<ReadFileResult, AcpError> {
    let meta = tokio::fs::metadata(target)
        .await
        .map_err(|e| AcpError::invalid_params().data(format!("cannot stat file: {e}")))?;
    if !meta.is_file() {
        return Err(AcpError::invalid_params().data("target is not a file"));
    }

    let size = meta.len();
    let image_mime = image_mime_for_path(target);
    if let Some(mime) = image_mime
        && mime != "image/svg+xml"
    {
        if size > MAX_IMAGE_BYTES as u64 {
            return Ok(ReadFileResult {
                path: norm,
                binary: true,
                truncated: true,
                size,
                content: None,
                mime_type: Some(mime),
                encoding: None,
            });
        }
        let mut buf = Vec::with_capacity(size as usize);
        tokio::fs::File::open(target)
            .await
            .map_err(|e| AcpError::internal_error().data(format!("cannot open file: {e}")))?
            .take((MAX_IMAGE_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .await
            .map_err(|e| AcpError::internal_error().data(format!("cannot read file: {e}")))?;
        let truncated = buf.len() > MAX_IMAGE_BYTES;
        if truncated {
            return Ok(ReadFileResult {
                path: norm,
                binary: true,
                truncated: true,
                size,
                content: None,
                mime_type: Some(mime),
                encoding: None,
            });
        }
        return Ok(ReadFileResult {
            path: norm,
            binary: true,
            truncated: false,
            size,
            content: Some(BASE64_STANDARD.encode(&buf)),
            mime_type: Some(mime),
            encoding: Some("base64"),
        });
    }

    let file = tokio::fs::File::open(target)
        .await
        .map_err(|e| AcpError::internal_error().data(format!("cannot open file: {e}")))?;
    let mut buf = Vec::with_capacity((size as usize).min(MAX_READ_BYTES + 1));
    file.take((MAX_READ_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .await
        .map_err(|e| AcpError::internal_error().data(format!("cannot read file: {e}")))?;

    let truncated = buf.len() > MAX_READ_BYTES;
    if truncated {
        buf.truncate(MAX_READ_BYTES);
    }

    let is_binary = buf.iter().take(8192).any(|&b| b == 0);
    if is_binary {
        return Ok(ReadFileResult {
            path: norm,
            binary: true,
            truncated,
            size,
            content: None,
            mime_type: image_mime,
            encoding: None,
        });
    }

    match String::from_utf8(buf) {
        Ok(content) => Ok(ReadFileResult {
            path: norm,
            binary: false,
            truncated,
            size,
            content: Some(content),
            mime_type: image_mime,
            encoding: Some("utf8"),
        }),
        Err(_) => Ok(ReadFileResult {
            path: norm,
            binary: true,
            truncated,
            size,
            content: None,
            mime_type: image_mime,
            encoding: None,
        }),
    }
}

async fn handle_list_dir(
    state: &ServerState,
    request: UntypedMessage,
) -> Result<serde_json::Value, AcpError> {
    let params: ListDirParams = if request.params.is_null() {
        ListDirParams::default()
    } else {
        serde_json::from_value(request.params)
            .map_err(|e| AcpError::invalid_params().data(e.to_string()))?
    };
    let root = resolve_session_root(state, params.session_id.as_deref()).await?;
    let res = list_dir_inner(&root, params.path.as_deref().unwrap_or("")).await?;
    serde_json::to_value(res).map_err(|e| AcpError::internal_error().data(e.to_string()))
}

async fn resolve_session_changed_file(
    state: &ServerState,
    session_id: Option<&str>,
    raw_path: &str,
) -> Option<PathBuf> {
    let sid = session_id?.trim();
    if sid.is_empty() || raw_path.contains('\0') {
        return None;
    }
    let req_path = Path::new(raw_path);
    if !req_path.is_absolute() || req_path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let canonical = tokio::fs::canonicalize(req_path).await.ok()?;
    let changes = state.session_manager.load_changes(&drift_core::SessionId(sid.to_string())).await;
    for entry in changes {
        let Some(recorded) = entry.get("path").and_then(|v| v.as_str()) else {
            continue;
        };
        if recorded == raw_path {
            return Some(canonical);
        }
        if let Ok(rec_canonical) = tokio::fs::canonicalize(recorded).await
            && rec_canonical == canonical
        {
            return Some(canonical);
        }
    }
    None
}

async fn handle_read_file(
    state: &ServerState,
    request: UntypedMessage,
) -> Result<serde_json::Value, AcpError> {
    let params: ReadFileParams = serde_json::from_value(request.params)
        .map_err(|e| AcpError::invalid_params().data(e.to_string()))?;
    let root = resolve_session_root(state, params.session_id.as_deref()).await?;
    let res = match read_file_inner(&root, &params.path).await {
        Ok(res) => res,
        Err(err) => {
            if let Some(target) =
                resolve_session_changed_file(state, params.session_id.as_deref(), &params.path)
                    .await
            {
                read_file_at(&target, params.path).await?
            } else {
                return Err(err);
            }
        }
    };
    serde_json::to_value(res).map_err(|e| AcpError::internal_error().data(e.to_string()))
}

#[cfg(test)]
mod scheduler_tests {
    use super::*;

    #[test]
    fn scheduler_uses_live_next_fire_time_and_recurring_metadata() {
        let (task, _, cell) = drift_core::background_task::BackgroundTaskInfo::new(
            "task-3".into(),
            "schedule_wakeup".into(),
            "fallback".into(),
        );
        *cell.write().unwrap() = Some(serde_json::json!({
            "reason": "Review pull request", "next_run_at": "2026-12-19T20:00:00Z",
            "recurring": true, "interval_seconds": 300.0,
        }));
        let json = serde_json::to_value(scheduler_timer_from_task(task)).unwrap();
        assert_eq!(json["id"], "task-3");
        assert_eq!(json["reason"], "Review pull request");
        assert_eq!(json["recurring"], true);
        assert_eq!(json["nextRunAt"], "2026-12-19T20:00:00Z");
        assert_eq!(json["intervalSeconds"], 300.0);
    }

    #[test]
    fn scheduler_represents_firing_timer_without_fake_next_run() {
        let (task, _, cell) = drift_core::background_task::BackgroundTaskInfo::new(
            "task-5".into(),
            "schedule_wakeup".into(),
            "fallback".into(),
        );
        *cell.write().unwrap() = Some(serde_json::json!({
            "reason": "Run check", "next_run_at": null, "recurring": false,
            "interval_seconds": null,
        }));
        let json = serde_json::to_value(scheduler_timer_from_task(task)).unwrap();
        assert!(json["nextRunAt"].is_null());
        assert_eq!(json["recurring"], false);
        assert_eq!(json["reason"], "Run check");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn peer_inventory_strips_unexpected_capabilities_and_credentials() {
        let record = serde_json::json!({
            "agent_key": "a1", "address": "127.0.0.1", "port": 8765,
            "description": "test", "auth": "token", "connected": true,
            "tls": true, "last_used": "2026-12-19", "attached_sessions": ["s1"],
            "capabilities": {"private_key": "SECRET_CAPABILITY"},
            "access_token": "SECRET_TOKEN"
        });
        let sanitized = public_peer_metadata(&record, None).unwrap();
        assert!(public_peer_metadata(&record, Some("other-session")).is_none());
        assert!(public_peer_metadata(&record, Some("s1")).is_some());
        assert_eq!(sanitized["connected"], true);
        assert_eq!(sanitized["attached_sessions"], serde_json::json!(["s1"]));
        assert!(!sanitized.to_string().contains("SECRET"));
        assert!(public_peer_metadata(&serde_json::json!({"agent_key": "bad"}), None).is_none());
    }

    #[tokio::test]
    async fn list_dir_sorts_dirs_first_and_skips_git() {
        let dir = tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        tokio::fs::create_dir(root.join(".git")).await.unwrap();
        tokio::fs::create_dir(root.join("src")).await.unwrap();
        tokio::fs::create_dir(root.join("assets")).await.unwrap();
        tokio::fs::write(root.join("README.md"), b"hello").await.unwrap();
        tokio::fs::write(root.join("Cargo.toml"), b"[package]").await.unwrap();

        let res = list_dir_inner(&root, "").await.unwrap();
        let names: Vec<(&str, bool)> =
            res.entries.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
        assert_eq!(
            names,
            vec![("assets", true), ("src", true), ("Cargo.toml", false), ("README.md", false),]
        );
        assert!(!res.truncated);
    }

    #[tokio::test]
    async fn rejects_path_traversal_and_absolute_paths() {
        let dir = tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        assert!(list_dir_inner(&root, "../etc").await.is_err());
        assert!(list_dir_inner(&root, "/etc").await.is_err());
        assert!(read_file_inner(&root, "../secret").await.is_err());
        assert!(read_file_inner(&root, "/etc/passwd").await.is_err());
    }

    #[tokio::test]
    async fn read_file_handles_text_and_binary() {
        let dir = tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        tokio::fs::create_dir(root.join("src")).await.unwrap();
        tokio::fs::write(root.join("src/main.rs"), b"fn main() {}\n").await.unwrap();
        tokio::fs::write(root.join("blob.bin"), &[0u8, 1, 2, 3]).await.unwrap();

        let text = read_file_inner(&root, "src/main.rs").await.unwrap();
        assert!(!text.binary);
        assert!(!text.truncated);
        assert_eq!(text.path, "src/main.rs");
        assert_eq!(text.content.as_deref(), Some("fn main() {}\n"));

        let bin = read_file_inner(&root, "blob.bin").await.unwrap();
        assert!(bin.binary);
        assert!(bin.content.is_none());
        assert!(bin.mime_type.is_none());
    }

    #[tokio::test]
    async fn read_file_accepts_absolute_path_within_workspace() {
        let dir = tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        tokio::fs::create_dir_all(root.join("plans/case")).await.unwrap();
        tokio::fs::write(root.join("plans/case/meeting.md"), b"# Notes\n").await.unwrap();

        let abs = root.join("plans/case/meeting.md");
        let res = read_file_inner(&root, abs.to_str().unwrap()).await.unwrap();
        assert!(!res.binary);
        assert_eq!(res.path, "plans/case/meeting.md");
        assert_eq!(res.content.as_deref(), Some("# Notes\n"));
    }

    #[tokio::test]
    async fn read_file_returns_base64_for_images_and_utf8_for_svg() {
        let dir = tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        let png_bytes = [0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
        tokio::fs::write(root.join("shot.png"), &png_bytes).await.unwrap();
        tokio::fs::write(root.join("icon.svg"), b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>")
            .await
            .unwrap();

        let png = read_file_inner(&root, "shot.png").await.unwrap();
        assert!(png.binary);
        assert!(!png.truncated);
        assert_eq!(png.mime_type, Some("image/png"));
        assert_eq!(png.encoding, Some("base64"));
        assert_eq!(png.content.as_deref(), Some(BASE64_STANDARD.encode(png_bytes).as_str()));

        let svg = read_file_inner(&root, "icon.svg").await.unwrap();
        assert!(!svg.binary);
        assert_eq!(svg.mime_type, Some("image/svg+xml"));
        assert_eq!(svg.encoding, Some("utf8"));
        assert!(svg.content.unwrap().contains("<svg"));
    }
}
