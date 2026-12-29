//! ACP extension methods for the persistent project registry:
//! - `_cc.leafai/project/list`
//! - `_cc.leafai/project/get`
//! - `_cc.leafai/project/create`
//! - `_cc.leafai/project/update`
//! - `_cc.leafai/project/discover`
//! - `_cc.leafai/project/import`
//!
//! Every request derives its owner strictly from the authenticated connection
//! context (`epoch.owner()` — `None` for local host stdio/unauthenticated
//! sockets, `Some(username)` for web-auth accounts), never from client input.
//! Records owned by another user are invisible and return not-found.
//! Mutations emit structured audit logs without sensitive data.

use std::collections::{BTreeMap, HashSet};

use agent_client_protocol::{Dispatch, Error as AcpError, UntypedMessage};
use drift_core::SessionId as DriftSessionId;
use drift_core::project::{
    CreateProjectInput, ProjectConfig, ProjectError, ProjectStore, UpdateProjectInput,
    validate_project_directory,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::acp_server::{ConnectionEpoch, ServerState};

pub(crate) const PROJECT_LIST_METHOD: &str = "_cc.leafai/project/list";
pub(crate) const PROJECT_GET_METHOD: &str = "_cc.leafai/project/get";
pub(crate) const PROJECT_CREATE_METHOD: &str = "_cc.leafai/project/create";
pub(crate) const PROJECT_UPDATE_METHOD: &str = "_cc.leafai/project/update";
pub(crate) const PROJECT_DISCOVER_METHOD: &str = "_cc.leafai/project/discover";
pub(crate) const PROJECT_IMPORT_METHOD: &str = "_cc.leafai/project/import";

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListProjectsParams {
    #[serde(default)]
    include_archived: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetProjectParams {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateProjectParams {
    directory: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateProjectParams {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    archived: Option<bool>,
    #[serde(default)]
    expected_revision: Option<u64>,
    #[serde(default)]
    config: Option<ProjectConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportProjectsParams {
    directories: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveredCandidate {
    canonical_dir: String,
    suggested_name: String,
    session_count: usize,
    already_registered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SkippedCandidate {
    directory: String,
    reason: String,
    session_count: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportedProjectResult {
    project: drift_core::project::Project,
    created: bool,
    associated_sessions: usize,
}

pub(crate) fn is_project_method(method: &str) -> bool {
    matches!(
        method,
        PROJECT_LIST_METHOD
            | PROJECT_GET_METHOD
            | PROJECT_CREATE_METHOD
            | PROJECT_UPDATE_METHOD
            | PROJECT_DISCOVER_METHOD
            | PROJECT_IMPORT_METHOD
    )
}

pub(crate) async fn handle_dispatch(
    state: &ServerState,
    message: Dispatch,
    epoch: &ConnectionEpoch,
) -> bool {
    let Dispatch::Request(request, responder) = message else {
        return false;
    };
    let owner = epoch.owner();
    let method = request.method().to_string();
    let result = match method.as_str() {
        PROJECT_LIST_METHOD => handle_list(state, request, owner).await,
        PROJECT_GET_METHOD => handle_get(state, request, owner).await,
        PROJECT_CREATE_METHOD => handle_create(state, request, owner).await,
        PROJECT_UPDATE_METHOD => handle_update(state, request, owner).await,
        PROJECT_DISCOVER_METHOD => handle_discover(state, epoch).await,
        PROJECT_IMPORT_METHOD => handle_import(state, request, epoch).await,
        _ => return false,
    };
    if let Err(e) = responder.respond_with_result(result) {
        warn!("{method}: failed to send response: {e}");
    }
    true
}

pub(crate) fn project_store(state: &ServerState) -> Result<ProjectStore, AcpError> {
    let base_dir = state
        .session_manager
        .persistence_base_dir()
        .map(std::path::Path::to_path_buf)
        .or_else(|| dirs::home_dir().map(|h| h.join(".drift")))
        .ok_or_else(|| AcpError::internal_error().data("project persistence is unavailable"))?;
    Ok(ProjectStore::new(base_dir))
}

fn map_project_error(err: ProjectError) -> AcpError {
    match err {
        ProjectError::NotFound(_)
        | ProjectError::InvalidInput(_)
        | ProjectError::DuplicateDirectory(_) => AcpError::invalid_params().data(err.to_string()),
        ProjectError::Conflict { expected, actual, .. } => {
            AcpError::invalid_params().data(serde_json::json!({
                "code": "conflict",
                "message": err.to_string(),
                "expectedRevision": expected,
                "actualRevision": actual,
            }))
        }
        ProjectError::UnsupportedSchema(_)
        | ProjectError::CorruptRegistry { .. }
        | ProjectError::Io(_)
        | ProjectError::Json(_) => AcpError::internal_error().data(err.to_string()),
    }
}

async fn list_owner_scoped_entries(
    state: &ServerState,
    epoch: &ConnectionEpoch,
) -> Vec<(String, Option<String>)> {
    let mut entries = match state.session_manager.list_all_persisted_session_entries().await {
        Ok(list) => list,
        Err(e) => {
            warn!("project discovery: failed to list persisted sessions: {e}");
            Vec::new()
        }
    };
    let persisted_ids: HashSet<String> = entries.iter().map(|e| e.metadata.id.clone()).collect();
    for active in state.session_manager.list_active_session_entries().await {
        if !persisted_ids.contains(&active.metadata.id) {
            entries.push(active);
        }
    }
    entries
        .into_iter()
        .filter(|e| {
            state.connections.permits_listed(&e.metadata.id, e.metadata.owner.as_deref(), epoch)
        })
        .map(|e| (e.metadata.id, e.metadata.cwd))
        .collect()
}

fn suggested_name_for(canonical_path: &std::path::Path, canonical_dir: &str) -> String {
    canonical_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| canonical_dir.to_string())
}

async fn handle_list(
    state: &ServerState,
    request: UntypedMessage,
    owner: Option<&str>,
) -> Result<serde_json::Value, AcpError> {
    let params: ListProjectsParams = if request.params().is_null() {
        ListProjectsParams::default()
    } else {
        serde_json::from_value(request.params().clone()).map_err(|_| {
            AcpError::invalid_params().data("invalid _cc.leafai/project/list request")
        })?
    };
    let store = project_store(state)?;
    let owner = owner.map(str::to_string);
    let projects =
        tokio::task::spawn_blocking(move || store.list(owner.as_deref(), params.include_archived))
            .await
            .map_err(|e| AcpError::internal_error().data(format!("project task panicked: {e}")))?
            .map_err(map_project_error)?;
    Ok(serde_json::json!({ "projects": projects }))
}

async fn handle_get(
    state: &ServerState,
    request: UntypedMessage,
    owner: Option<&str>,
) -> Result<serde_json::Value, AcpError> {
    let params: GetProjectParams = serde_json::from_value(request.params().clone())
        .map_err(|_| AcpError::invalid_params().data("invalid _cc.leafai/project/get request"))?;
    let store = project_store(state)?;
    let owner = owner.map(str::to_string);
    let project = tokio::task::spawn_blocking(move || store.get(owner.as_deref(), &params.id))
        .await
        .map_err(|e| AcpError::internal_error().data(format!("project task panicked: {e}")))?
        .map_err(map_project_error)?;
    Ok(serde_json::json!({ "project": project }))
}

async fn handle_create(
    state: &ServerState,
    request: UntypedMessage,
    owner: Option<&str>,
) -> Result<serde_json::Value, AcpError> {
    let params: CreateProjectParams =
        serde_json::from_value(request.params().clone()).map_err(|_| {
            AcpError::invalid_params().data("invalid _cc.leafai/project/create request")
        })?;
    let store = project_store(state)?;
    let owner_label = owner.unwrap_or("host").to_string();
    let owner = owner.map(str::to_string);
    let input = CreateProjectInput {
        canonical_dir: params.directory,
        name: params.name,
        description: params.description,
    };
    let project = tokio::task::spawn_blocking(move || store.create(owner.as_deref(), input))
        .await
        .map_err(|e| AcpError::internal_error().data(format!("project task panicked: {e}")))?
        .map_err(map_project_error)?;
    info!(
        target: "drift::audit::project",
        action = "create",
        owner = %owner_label,
        project_id = %project.id,
        revision = project.revision,
        "project created"
    );
    Ok(serde_json::json!({ "project": project }))
}

async fn handle_update(
    state: &ServerState,
    request: UntypedMessage,
    owner: Option<&str>,
) -> Result<serde_json::Value, AcpError> {
    let params: UpdateProjectParams =
        serde_json::from_value(request.params().clone()).map_err(|_| {
            AcpError::invalid_params().data("invalid _cc.leafai/project/update request")
        })?;
    let store = project_store(state)?;
    let owner_label = owner.unwrap_or("host").to_string();
    let owner = owner.map(str::to_string);
    let archived_intent = params.archived;
    if let Some(ref cfg) = params.config
        && let Some(ref provider) = cfg.default_provider
    {
        let trimmed = provider.trim();
        if !trimmed.is_empty()
            && !state.config.providers.is_empty()
            && !state.config.providers.contains_key(trimmed)
        {
            return Err(AcpError::invalid_params()
                .data(format!("unknown defaultProvider '{trimmed}': not configured on server")));
        }
    }
    let patch = UpdateProjectInput {
        name: params.name,
        description: params.description,
        archived: params.archived,
        expected_revision: params.expected_revision,
        config: params.config,
    };
    let project =
        tokio::task::spawn_blocking(move || store.update(owner.as_deref(), &params.id, patch))
            .await
            .map_err(|e| AcpError::internal_error().data(format!("project task panicked: {e}")))?
            .map_err(map_project_error)?;
    let action = match archived_intent {
        Some(true) => "archive",
        Some(false) => "unarchive",
        None => "update",
    };
    info!(
        target: "drift::audit::project",
        action,
        owner = %owner_label,
        project_id = %project.id,
        revision = project.revision,
        "project updated"
    );
    Ok(serde_json::json!({ "project": project }))
}

async fn handle_discover(
    state: &ServerState,
    epoch: &ConnectionEpoch,
) -> Result<serde_json::Value, AcpError> {
    let store = project_store(state)?;
    let owner = epoch.owner().map(str::to_string);
    let store_base = store
        .registry_path()
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf();
    let owner_c = owner.clone();
    let existing = tokio::task::spawn_blocking(move || {
        ProjectStore::new(store_base).list(owner_c.as_deref(), true)
    })
    .await
    .map_err(|e| AcpError::internal_error().data(format!("project task panicked: {e}")))?
    .map_err(map_project_error)?;
    let existing_by_dir: BTreeMap<String, String> =
        existing.into_iter().map(|p| (p.canonical_dir, p.id)).collect();

    let session_entries = list_owner_scoped_entries(state, epoch).await;
    let mut valid_counts: BTreeMap<String, (String, usize)> = BTreeMap::new();
    let mut skipped_counts: BTreeMap<String, (String, usize)> = BTreeMap::new();

    for (_sid, maybe_cwd) in session_entries {
        let Some(raw_cwd) = maybe_cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            let entry = skipped_counts
                .entry("(no working directory)".to_string())
                .or_insert_with(|| ("session has no recorded working directory".to_string(), 0));
            entry.1 += 1;
            continue;
        };
        match validate_project_directory(raw_cwd) {
            Ok(canonical_path) => {
                let canonical_dir = canonical_path.to_string_lossy().into_owned();
                let name = suggested_name_for(&canonical_path, &canonical_dir);
                let entry = valid_counts.entry(canonical_dir).or_insert((name, 0));
                entry.1 += 1;
            }
            Err(err) => {
                let entry = skipped_counts
                    .entry(raw_cwd.to_string())
                    .or_insert_with(|| (err.to_string(), 0));
                entry.1 += 1;
            }
        }
    }

    let candidates: Vec<DiscoveredCandidate> = valid_counts
        .into_iter()
        .map(|(canonical_dir, (suggested_name, session_count))| {
            let project_id = existing_by_dir.get(&canonical_dir).cloned();
            DiscoveredCandidate {
                canonical_dir,
                suggested_name,
                session_count,
                already_registered: project_id.is_some(),
                project_id,
            }
        })
        .collect();
    let skipped: Vec<SkippedCandidate> = skipped_counts
        .into_iter()
        .map(|(directory, (reason, session_count))| SkippedCandidate {
            directory,
            reason,
            session_count,
        })
        .collect();

    Ok(serde_json::json!({ "candidates": candidates, "skipped": skipped }))
}

async fn handle_import(
    state: &ServerState,
    request: UntypedMessage,
    epoch: &ConnectionEpoch,
) -> Result<serde_json::Value, AcpError> {
    let params: ImportProjectsParams =
        serde_json::from_value(request.params().clone()).map_err(|_| {
            AcpError::invalid_params().data("invalid _cc.leafai/project/import request")
        })?;
    let store = project_store(state)?;
    let owner_label = epoch.owner().unwrap_or("host").to_string();
    let owner = epoch.owner().map(str::to_string);

    let session_entries = list_owner_scoped_entries(state, epoch).await;
    let mut sessions_by_dir: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (sid, maybe_cwd) in session_entries {
        if let Some(raw_cwd) = maybe_cwd.as_deref().map(str::trim).filter(|s| !s.is_empty())
            && let Ok(canonical_path) = validate_project_directory(raw_cwd)
        {
            let canonical_dir = canonical_path.to_string_lossy().into_owned();
            sessions_by_dir.entry(canonical_dir).or_default().push(sid);
        }
    }

    let mut seen_dirs = HashSet::new();
    let mut imported: Vec<ImportedProjectResult> = Vec::new();
    let mut skipped: Vec<SkippedCandidate> = Vec::new();

    for raw_dir in params.directories {
        let canonical_path = match validate_project_directory(&raw_dir) {
            Ok(p) => p,
            Err(err) => {
                skipped.push(SkippedCandidate {
                    directory: raw_dir,
                    reason: err.to_string(),
                    session_count: 0,
                });
                continue;
            }
        };
        let canonical_dir = canonical_path.to_string_lossy().into_owned();
        if !seen_dirs.insert(canonical_dir.clone()) {
            continue;
        }
        let store_base = store
            .registry_path()
            .parent()
            .and_then(|p| p.parent())
            .unwrap_or_else(|| std::path::Path::new("."))
            .to_path_buf();
        let owner_c = owner.clone();
        let dir_c = canonical_dir.clone();
        let name_c = suggested_name_for(&canonical_path, &canonical_dir);
        let (project, created) = tokio::task::spawn_blocking(move || {
            let s = ProjectStore::new(store_base);
            if let Some(existing) = s.find_by_canonical_dir(owner_c.as_deref(), &dir_c)? {
                return Ok::<_, ProjectError>((existing, false));
            }
            let created = s.create(
                owner_c.as_deref(),
                CreateProjectInput { canonical_dir: dir_c, name: Some(name_c), description: None },
            )?;
            Ok((created, true))
        })
        .await
        .map_err(|e| AcpError::internal_error().data(format!("project task panicked: {e}")))?
        .map_err(map_project_error)?;

        let mut associated_sessions = 0usize;
        if let Some(sids) = sessions_by_dir.get(&canonical_dir) {
            for sid_str in sids {
                let sid = DriftSessionId(sid_str.clone());
                if let Some(session_store) = state.session_manager.session_store(&sid).await
                    && let Ok(mut meta) = session_store.load_metadata()
                    && meta.project_id.is_none()
                {
                    meta.project_id = Some(project.id.clone());
                    if session_store.write_metadata(&meta).is_ok() {
                        associated_sessions += 1;
                    }
                }
            }
        }

        info!(
            target: "drift::audit::project",
            action = "import",
            owner = %owner_label,
            project_id = %project.id,
            created,
            associated_sessions,
            "project imported from historical discovery"
        );
        imported.push(ImportedProjectResult { project, created, associated_sessions });
    }

    Ok(serde_json::json!({ "imported": imported, "skipped": skipped }))
}
