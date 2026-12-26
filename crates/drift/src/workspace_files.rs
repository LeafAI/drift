//! ACP extension methods for browsing the session working directory (`_cc.leafai/workspace/list_dir`)
//! and reading file contents (`_cc.leafai/workspace/read_file`) from the web UI.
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

pub(crate) const WORKSPACE_LIST_DIR_METHOD: &str = "_cc.leafai/workspace/list_dir";
pub(crate) const WORKSPACE_READ_FILE_METHOD: &str = "_cc.leafai/workspace/read_file";
pub(crate) const SESSION_PLAN_METHOD: &str = "_cc.leafai/session/plan";
pub(crate) const SESSION_SCHEDULER_METHOD: &str = "_cc.leafai/session/scheduler";
pub(crate) const WORKSPACE_INVENTORY_METHOD: &str = "_cc.leafai/workspace/inventory";
pub(crate) const WORKSPACE_PROJECT_DIRS_METHOD: &str = "_cc.leafai/workspace/project_dirs";
pub(crate) const WORKSPACE_PROJECT_MKDIR_METHOD: &str = "_cc.leafai/workspace/project_mkdir";

/// Whether [`handle_dispatch`] answers `method`.
pub(crate) fn is_workspace_method(method: &str) -> bool {
    matches!(
        method,
        WORKSPACE_LIST_DIR_METHOD
            | WORKSPACE_READ_FILE_METHOD
            | SESSION_PLAN_METHOD
            | SESSION_SCHEDULER_METHOD
            | WORKSPACE_INVENTORY_METHOD
            | WORKSPACE_PROJECT_DIRS_METHOD
            | WORKSPACE_PROJECT_MKDIR_METHOD
    )
}

const MAX_DIR_ENTRIES: usize = 1000;
const MAX_PROJECT_DIR_ENTRIES: usize = 150;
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectMkdirParams {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    path: Option<String>,
    name: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectDirEntry {
    name: String,
    path: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectDirsResult {
    root: String,
    path: String,
    entries: Vec<ProjectDirEntry>,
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

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceInventoryParams {
    #[serde(default)]
    session_id: Option<String>,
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
        WORKSPACE_PROJECT_DIRS_METHOD => handle_project_dirs(state, request, owner).await,
        WORKSPACE_PROJECT_MKDIR_METHOD => handle_project_mkdir(state, request, owner).await,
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
        .session_brief(&sid)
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
    if let Some(sid) = session_filter
        && !attached.contains(&sid)
    {
        return None;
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
    let is_host = crate::config::DriftConfig::load()
        .map(|cfg| cfg.web.is_host_owner(owner))
        .unwrap_or(owner.is_none());
    let params: WorkspaceInventoryParams =
        serde_json::from_value(request.params().clone()).unwrap_or_default();
    let session_id = params.session_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let (sid, cwd) = match session_id {
        Some(raw_sid) => {
            let sid = drift_core::SessionId(raw_sid);
            if !state.connections.may_share(&sid.0, owner) {
                return Err(AcpError::invalid_params().data("unknown session"));
            }
            let session = state
                .session_manager
                .session_brief(&sid)
                .await
                .map_err(|_| AcpError::invalid_params().data("unknown session"))?;
            let cwd = session.cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            (Some(sid), cwd)
        }
        None if !is_host => {
            return Err(AcpError::invalid_params().data("sessionId is required"));
        }
        None => (None, std::env::current_dir().unwrap_or_default()),
    };
    let home = if is_host { dirs::home_dir() } else { None };
    let mut skills = drift_tools::plugin_content::list_local_skills(&cwd, home.as_deref())
        .into_iter()
        .map(|name| serde_json::json!({"name":name,"source":"local"}))
        .collect::<Vec<_>>();
    let mut warnings: Vec<&str> = Vec::new();
    // Installed plugin registry is shared with the entire daemon and is not
    // exposed across authenticated accounts.
    if is_host {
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
    if is_host {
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
    let live_tools = if is_host {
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
    let peer_filter = if is_host { None } else { sid.as_ref().map(|s| s.0.as_str()) };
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
        "scope": if is_host { "host" } else { "project" }}))
}

async fn resolve_session_root(
    state: &ServerState,
    session_id: Option<&str>,
) -> Result<PathBuf, AcpError> {
    let session_cwd = match session_id {
        Some(sid) if !sid.trim().is_empty() => state
            .session_manager
            .session_brief(&drift_core::SessionId(sid.to_string()))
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

/// Browse only directories within a canonical, authorized project root.
/// Hidden folders and symlinks are omitted to prevent exposing sensitive
/// directory names or traversing outside the selected project root.
async fn list_project_dirs_inner(root: &Path, path: &str) -> Result<ProjectDirsResult, AcpError> {
    // The folder picker intentionally cannot enumerate hidden folders, even
    // through a manually supplied relative path.
    if Path::new(path).components().any(|c| match c {
        Component::Normal(seg) => seg.to_string_lossy().starts_with('.'),
        _ => false,
    }) {
        return Err(AcpError::invalid_params().data("hidden directories are not browsable"));
    }
    let (target, norm) = resolve_within_root(root, path).await?;
    if !tokio::fs::metadata(&target).await.map(|m| m.is_dir()).unwrap_or(false) {
        return Err(AcpError::invalid_params().data("target is not a directory"));
    }
    let mut rd = tokio::fs::read_dir(&target)
        .await
        .map_err(|_| AcpError::invalid_params().data("cannot browse project directory"))?;
    let mut entries = Vec::new();
    while let Some(entry) = rd
        .next_entry()
        .await
        .map_err(|_| AcpError::internal_error().data("cannot read directory entries"))?
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == ".git" {
            continue;
        }
        // Do not allow symlinked directories even if they happen to resolve
        // inside the browsing root: avoids switching roots via filesystem races.
        if !entry.file_type().await.is_ok_and(|ty| ty.is_dir()) {
            continue;
        }
        let rel = if norm.is_empty() { name.clone() } else { format!("{norm}/{name}") };
        entries.push(ProjectDirEntry { name, path: rel });
    }
    entries.sort_by(|a, b| {
        a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.name.cmp(&b.name))
    });
    let truncated = entries.len() > MAX_PROJECT_DIR_ENTRIES;
    entries.truncate(MAX_PROJECT_DIR_ENTRIES);
    Ok(ProjectDirsResult {
        root: root.to_string_lossy().into_owned(),
        path: norm,
        entries,
        truncated,
    })
}

/// The public browsing surface is deliberately narrower than _cc.leafai/workspace/list_dir.
/// Host-only clients may browse beneath the serving process's workspace; signed-in
/// users need an already-owned session and may browse *within its project root*.
/// A typed absolute path is still accepted for newly created projects, but the
/// browse API never enumerates arbitrary directories in the server filesystem.
async fn handle_project_dirs(
    state: &ServerState,
    request: UntypedMessage,
    owner: Option<&str>,
) -> Result<serde_json::Value, AcpError> {
    let params: ListDirParams = serde_json::from_value(request.params().clone())
        .map_err(|_| AcpError::invalid_params().data("invalid project folder request"))?;
    let canonical = authorized_project_root(state, params.session_id, owner).await?;
    let res = list_project_dirs_inner(&canonical, params.path.as_deref().unwrap_or("")).await?;
    serde_json::to_value(res)
        .map_err(|_| AcpError::internal_error().data("cannot serialize project folders"))
}

async fn authorized_project_root(
    state: &ServerState,
    session_id: Option<String>,
    owner: Option<&str>,
) -> Result<PathBuf, AcpError> {
    let root = if let Some(sid) = session_id.filter(|s| !s.trim().is_empty()) {
        if !state.connections.may_share(&sid, owner) {
            return Err(AcpError::invalid_params().data("unknown session"));
        }
        // Active sessions are in memory; old closed sessions may exist only
        // on disk. The unauthenticated host may reopen their *metadata* to
        // find the recorded directory without restoring/mutating the session.
        // For authenticated accounts we require a live owned session: scanning
        // persisted records without an owner field would expose other users.
        let live = state
            .session_manager
            .session_brief(&drift_core::SessionId(sid.clone()))
            .await
            .ok()
            .and_then(|s| s.cwd);
        let persisted = if live.is_none() && owner.is_none() {
            state
                .session_manager
                .list_session_summaries()
                .await
                .ok()
                .and_then(|items| items.into_iter().find(|entry| entry.metadata.id == sid))
                .and_then(|entry| {
                    entry.metadata.cwd.map(PathBuf::from).or_else(|| std::env::current_dir().ok())
                })
        } else {
            None
        };
        live.or(persisted).ok_or_else(|| {
            AcpError::invalid_params()
                .data("session project is unavailable; open the session first")
        })?
    } else if owner.is_none() {
        std::env::current_dir()
            .map_err(|_| AcpError::internal_error().data("no server workspace"))?
    } else {
        return Err(
            AcpError::invalid_params().data("select an owned project session to browse folders")
        );
    };
    let canonical = tokio::fs::canonicalize(root)
        .await
        .map_err(|_| AcpError::invalid_params().data("project directory unavailable"))?;
    Ok(canonical)
}

/// A new directory is allowed only below the serving workspace (host-only)
/// or below an owned session's project root. The name is a single visible path
/// component: no traversal, absolute path, hidden folder or slash escapes.
fn valid_project_folder_name(name: &str) -> bool {
    !name.is_empty()
        && name == name.trim()
        && name.len() <= 120
        && name != "."
        && name != ".."
        && !name.starts_with('.')
        && !name.chars().any(|c| c == '/' || c == '\\' || c == '\0' || c.is_control())
}

async fn create_project_dir_inner(root: &Path, rel: &str, name: &str) -> Result<String, AcpError> {
    if !valid_project_folder_name(name) {
        return Err(AcpError::invalid_params().data("invalid project folder name"));
    }
    if Path::new(rel).components().any(|c| match c {
        Component::Normal(seg) => seg.to_string_lossy().starts_with('.'),
        _ => false,
    }) {
        return Err(AcpError::invalid_params().data("hidden directories are not browsable"));
    }
    let (parent, norm) = resolve_within_root(root, rel).await?;
    if !tokio::fs::metadata(&parent).await.is_ok_and(|m| m.is_dir()) {
        return Err(AcpError::invalid_params().data("parent must be a directory"));
    }
    let path = parent.join(name);
    tokio::fs::create_dir(&path).await.map_err(|_| {
        AcpError::invalid_params()
            .data("cannot create project folder (exists or permission denied)")
    })?;
    Ok(if norm.is_empty() { name.to_string() } else { format!("{norm}/{name}") })
}

async fn handle_project_mkdir(
    state: &ServerState,
    request: UntypedMessage,
    owner: Option<&str>,
) -> Result<serde_json::Value, AcpError> {
    let params: ProjectMkdirParams = serde_json::from_value(request.params().clone())
        .map_err(|_| AcpError::invalid_params().data("invalid create-folder request"))?;
    let canonical = authorized_project_root(state, params.session_id, owner).await?;
    let path =
        create_project_dir_inner(&canonical, params.path.as_deref().unwrap_or(""), &params.name)
            .await?;
    Ok(serde_json::json!({"root": canonical.to_string_lossy(), "path": path}))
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
    async fn project_folder_creation_only_allows_one_safe_component() {
        let temp = tempdir().unwrap();
        let root = tokio::fs::canonicalize(temp.path()).await.unwrap();
        tokio::fs::create_dir(root.join("projects")).await.unwrap();
        for bad in ["", "..", ".private", "nested/folder", "other\\folder", " bad", "a\0b"] {
            assert!(!valid_project_folder_name(bad), "accepted {bad:?}");
            assert!(create_project_dir_inner(&root, "projects", bad).await.is_err());
        }
        assert!(create_project_dir_inner(&root, "../", "escape").await.is_err());
        assert!(create_project_dir_inner(&root, ".private", "escape").await.is_err());
        let created = create_project_dir_inner(&root, "projects", "my-repo").await.unwrap();
        assert_eq!(created, "projects/my-repo");
        assert!(root.join(&created).is_dir());
        assert!(create_project_dir_inner(&root, "projects", "my-repo").await.is_err());
        assert!(list_project_dirs_inner(&root, "projects/my-repo").await.is_ok());
    }

    #[tokio::test]
    async fn project_browser_lists_directories_only_and_stays_within_root() {
        let temp = tempdir().unwrap();
        let root = tokio::fs::canonicalize(temp.path()).await.unwrap();
        let dir = root.join("project");
        tokio::fs::create_dir(&dir).await.unwrap();
        tokio::fs::create_dir(root.join(".private")).await.unwrap();
        tokio::fs::write(root.join("notes.txt"), b"not a project").await.unwrap();
        tokio::fs::create_dir(dir.join("src")).await.unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("project", root.join("linked-project")).unwrap();
        let listed = list_project_dirs_inner(&root, "").await.unwrap();
        assert_eq!(listed.root, root.to_string_lossy());
        assert_eq!(listed.path, "");
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(listed.entries[0].name, "project");
        assert_eq!(listed.entries[0].path, "project");
        let nested = list_project_dirs_inner(&root, "project").await.unwrap();
        assert_eq!(nested.entries[0].path, "project/src");
        assert!(list_project_dirs_inner(&root, "../").await.is_err());
        assert!(list_project_dirs_inner(&root, ".private").await.is_err());
        assert!(list_project_dirs_inner(&root, "notes.txt").await.is_err());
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
