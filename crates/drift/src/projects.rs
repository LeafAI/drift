//! ACP extension methods for the persistent project registry:
//! - `project/list`
//! - `project/get`
//! - `project/create`
//! - `project/update`
//!
//! Every request derives its owner strictly from the authenticated connection
//! context (`epoch.owner()` — `None` for local host stdio/unauthenticated
//! sockets, `Some(username)` for web-auth accounts), never from client input.
//! Records owned by another user are invisible and return not-found.
//! Mutations emit structured audit logs without sensitive data.

use agent_client_protocol::{Dispatch, Error as AcpError, UntypedMessage};
use drift_core::project::{CreateProjectInput, ProjectError, ProjectStore, UpdateProjectInput};
use serde::Deserialize;
use tracing::{info, warn};

use crate::acp_server::ServerState;

pub(crate) const PROJECT_LIST_METHOD: &str = "project/list";
pub(crate) const PROJECT_GET_METHOD: &str = "project/get";
pub(crate) const PROJECT_CREATE_METHOD: &str = "project/create";
pub(crate) const PROJECT_UPDATE_METHOD: &str = "project/update";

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
}

pub(crate) fn is_project_method(method: &str) -> bool {
    matches!(
        method,
        PROJECT_LIST_METHOD | PROJECT_GET_METHOD | PROJECT_CREATE_METHOD | PROJECT_UPDATE_METHOD
    )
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
        PROJECT_LIST_METHOD => handle_list(state, request, owner).await,
        PROJECT_GET_METHOD => handle_get(state, request, owner).await,
        PROJECT_CREATE_METHOD => handle_create(state, request, owner).await,
        PROJECT_UPDATE_METHOD => handle_update(state, request, owner).await,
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

async fn handle_list(
    state: &ServerState,
    request: UntypedMessage,
    owner: Option<&str>,
) -> Result<serde_json::Value, AcpError> {
    let params: ListProjectsParams = if request.params().is_null() {
        ListProjectsParams::default()
    } else {
        serde_json::from_value(request.params().clone())
            .map_err(|_| AcpError::invalid_params().data("invalid project/list request"))?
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
        .map_err(|_| AcpError::invalid_params().data("invalid project/get request"))?;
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
    let params: CreateProjectParams = serde_json::from_value(request.params().clone())
        .map_err(|_| AcpError::invalid_params().data("invalid project/create request"))?;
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
    let params: UpdateProjectParams = serde_json::from_value(request.params().clone())
        .map_err(|_| AcpError::invalid_params().data("invalid project/update request"))?;
    let store = project_store(state)?;
    let owner_label = owner.unwrap_or("host").to_string();
    let owner = owner.map(str::to_string);
    let archived_intent = params.archived;
    let patch = UpdateProjectInput {
        name: params.name,
        description: params.description,
        archived: params.archived,
        expected_revision: params.expected_revision,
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
