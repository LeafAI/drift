//! ACP extension methods for typed, owner-scoped Drift Web persistence backed
//! by pure-Rust SQLite (`turso`) at `<data_root>/web.sqlite3`:
//! - `workspace/capabilities`
//! - `workspace/settings_get`
//! - `workspace/settings_save`
//! - `workspace/session_meta_list`
//! - `workspace/session_meta_update`
//! - `workspace/session_meta_bulk_archive`
//! - `workspace/activity_list`
//!
//! Every request derives its owner strictly from the authenticated connection
//! context (`epoch.owner()` — `None` for local host stdio/unauthenticated
//! sockets, `Some(username)` for web-auth accounts), never from client input.
//! Records owned by another user are invisible and cannot be mutated.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use agent_client_protocol::{Dispatch, Error as AcpError, UntypedMessage};
use drift_web::store::{
    OwnerScope, SaveOwnerSettingsInput, UpsertSessionMetaInput, WEB_SCHEMA_VERSION, WebStore,
    WebStoreError,
};
use serde::Deserialize;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::acp_server::{ConnectionEpoch, ServerState};

pub(crate) const WORKSPACE_CAPABILITIES_METHOD: &str = "workspace/capabilities";
pub(crate) const WORKSPACE_SETTINGS_GET_METHOD: &str = "workspace/settings_get";
pub(crate) const WORKSPACE_SETTINGS_SAVE_METHOD: &str = "workspace/settings_save";
pub(crate) const WORKSPACE_SESSION_META_LIST_METHOD: &str = "workspace/session_meta_list";
pub(crate) const WORKSPACE_SESSION_META_UPDATE_METHOD: &str = "workspace/session_meta_update";
pub(crate) const WORKSPACE_SESSION_META_BULK_ARCHIVE_METHOD: &str =
    "workspace/session_meta_bulk_archive";
pub(crate) const WORKSPACE_ACTIVITY_LIST_METHOD: &str = "workspace/activity_list";

const DEFAULT_SESSION_META_LIMIT: usize = 100;
const DEFAULT_ACTIVITY_LIMIT: usize = 100;

static WEB_STORES: OnceLock<Mutex<HashMap<PathBuf, Arc<WebStore>>>> = OnceLock::new();

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveSettingsParams {
    #[serde(default)]
    expected_revision: Option<u64>,
    #[serde(default)]
    default_thinking_effort: Option<String>,
    #[serde(default)]
    session_idle_timeout_sec: Option<u64>,
    #[serde(default)]
    explicit_approval_required: Option<bool>,
    #[serde(default)]
    project_default_provider: Option<Option<String>>,
    #[serde(default)]
    project_default_model: Option<Option<String>>,
    #[serde(default)]
    extra: Option<BTreeMap<String, serde_json::Value>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListSessionMetaParams {
    #[serde(default)]
    archived: Option<bool>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateSessionMetaParams {
    session_id: String,
    #[serde(default)]
    expected_revision: Option<u64>,
    #[serde(default)]
    custom_title: Option<Option<String>>,
    #[serde(default)]
    archived: Option<bool>,
    #[serde(default)]
    model_override: Option<Option<String>>,
    #[serde(default)]
    provider_override: Option<Option<String>>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BulkArchiveParams {
    session_ids: Vec<String>,
    archived: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityListParams {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    include_usage_summary: bool,
}

pub(crate) fn is_workspace_store_method(method: &str) -> bool {
    matches!(
        method,
        WORKSPACE_CAPABILITIES_METHOD
            | WORKSPACE_SETTINGS_GET_METHOD
            | WORKSPACE_SETTINGS_SAVE_METHOD
            | WORKSPACE_SESSION_META_LIST_METHOD
            | WORKSPACE_SESSION_META_UPDATE_METHOD
            | WORKSPACE_SESSION_META_BULK_ARCHIVE_METHOD
            | WORKSPACE_ACTIVITY_LIST_METHOD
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
    let method = request.method().to_string();
    let owner = match OwnerScope::from_authenticated(epoch.owner()) {
        Ok(scope) => scope,
        Err(err) => {
            let _ = responder.respond_with_result(Err(map_store_error(err)));
            return true;
        }
    };

    let result = match method.as_str() {
        WORKSPACE_CAPABILITIES_METHOD => handle_capabilities(&owner).await,
        WORKSPACE_SETTINGS_GET_METHOD => handle_settings_get(state, &owner).await,
        WORKSPACE_SETTINGS_SAVE_METHOD => handle_settings_save(state, request, &owner).await,
        WORKSPACE_SESSION_META_LIST_METHOD => {
            handle_session_meta_list(state, request, &owner).await
        }
        WORKSPACE_SESSION_META_UPDATE_METHOD => {
            handle_session_meta_update(state, request, &owner).await
        }
        WORKSPACE_SESSION_META_BULK_ARCHIVE_METHOD => {
            handle_session_meta_bulk_archive(state, request, &owner).await
        }
        WORKSPACE_ACTIVITY_LIST_METHOD => handle_activity_list(state, request, &owner).await,
        _ => return false,
    };

    if let Err(e) = responder.respond_with_result(result) {
        warn!("{method}: failed to send response: {e}");
    }
    true
}

fn data_root(state: &ServerState) -> Result<PathBuf, AcpError> {
    state
        .session_manager
        .persistence_base_dir()
        .map(std::path::Path::to_path_buf)
        .or_else(|| dirs::home_dir().map(|h| h.join(".drift")))
        .ok_or_else(|| AcpError::internal_error().data("workspace persistence is unavailable"))
}

async fn web_store(state: &ServerState) -> Result<Arc<WebStore>, AcpError> {
    let root = data_root(state)?;
    let map = WEB_STORES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().await;
    if let Some(existing) = guard.get(&root) {
        return Ok(Arc::clone(existing));
    }
    let store = Arc::new(WebStore::open_at_data_root(&root).await.map_err(map_store_error)?);
    guard.insert(root, Arc::clone(&store));
    Ok(store)
}

fn map_store_error(err: WebStoreError) -> AcpError {
    match err {
        WebStoreError::InvalidInput(_) | WebStoreError::NotFound(_) => {
            AcpError::invalid_params().data(serde_json::json!({
                "code": "invalid_input",
                "message": err.to_string(),
            }))
        }
        WebStoreError::Conflict {
            expected_revision,
            current_revision,
        } => AcpError::invalid_params().data(serde_json::json!({
            "code": "conflict",
            "message": format!(
                "revision conflict: expected {expected_revision}, current {current_revision}"
            ),
            "expectedRevision": expected_revision,
            "currentRevision": current_revision,
        })),
        WebStoreError::Unauthorized(_) => AcpError::new(
            -32001,
            err.to_string(),
        ),
        WebStoreError::IncompatibleVersion { found, supported } => {
            AcpError::internal_error().data(serde_json::json!({
                "code": "incompatible_schema_version",
                "message": err.to_string(),
                "foundVersion": found,
                "supportedVersion": supported,
            }))
        }
        WebStoreError::Corrupt(_)
        | WebStoreError::ReadOnly(_)
        | WebStoreError::DatabaseFull(_)
        | WebStoreError::Busy(_)
        | WebStoreError::Database(_)
        | WebStoreError::Io(_)
        | WebStoreError::Json(_) => AcpError::internal_error().data(serde_json::json!({
            "code": "storage_error",
            "message": err.to_string(),
        })),
    }
}

async fn handle_capabilities(owner: &OwnerScope) -> Result<serde_json::Value, AcpError> {
    Ok(serde_json::json!({
        "engine": "turso-pure-rust-sqlite3",
        "schemaVersion": WEB_SCHEMA_VERSION,
        "ownerScoped": true,
        "isHost": owner.is_host(),
        "methods": [
            WORKSPACE_CAPABILITIES_METHOD,
            WORKSPACE_SETTINGS_GET_METHOD,
            WORKSPACE_SETTINGS_SAVE_METHOD,
            WORKSPACE_SESSION_META_LIST_METHOD,
            WORKSPACE_SESSION_META_UPDATE_METHOD,
            WORKSPACE_SESSION_META_BULK_ARCHIVE_METHOD,
            WORKSPACE_ACTIVITY_LIST_METHOD,
        ],
    }))
}

async fn handle_settings_get(
    state: &ServerState,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let store = web_store(state).await?;
    let settings = store
        .get_owner_settings(owner)
        .await
        .map_err(map_store_error)?;
    serde_json::to_value(settings).map_err(|e| AcpError::internal_error().data(e.to_string()))
}

async fn handle_settings_save(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: SaveSettingsParams = serde_json::from_value(request.params().clone())
        .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?;
    let store = web_store(state).await?;
    let updated = store
        .save_owner_settings(
            owner,
            SaveOwnerSettingsInput {
                expected_revision: params.expected_revision,
                default_thinking_effort: params.default_thinking_effort,
                session_idle_timeout_sec: params.session_idle_timeout_sec,
                explicit_approval_required: params.explicit_approval_required,
                project_default_provider: params.project_default_provider,
                project_default_model: params.project_default_model,
                extra: params.extra,
            },
        )
        .await
        .map_err(map_store_error)?;

    let _ = store
        .record_activity_event(
            owner,
            "settings.updated",
            None,
            &format!("Updated owner settings to revision {}", updated.revision),
            None,
            None,
            None,
        )
        .await;
    info!(
        owner = owner.key(),
        revision = updated.revision,
        "workspace/settings_save succeeded"
    );
    serde_json::to_value(updated).map_err(|e| AcpError::internal_error().data(e.to_string()))
}

async fn handle_session_meta_list(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: ListSessionMetaParams = if request.params().is_null() {
        ListSessionMetaParams::default()
    } else {
        serde_json::from_value(request.params().clone())
            .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?
    };
    let store = web_store(state).await?;
    let items = store
        .list_session_meta(
            owner,
            params.archived,
            params.limit.unwrap_or(DEFAULT_SESSION_META_LIMIT),
            params.offset.unwrap_or(0),
        )
        .await
        .map_err(map_store_error)?;
    Ok(serde_json::json!({
        "items": items,
    }))
}

async fn handle_session_meta_update(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: UpdateSessionMetaParams = serde_json::from_value(request.params().clone())
        .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?;
    let store = web_store(state).await?;
    let updated = store
        .upsert_session_meta(
            owner,
            &params.session_id,
            UpsertSessionMetaInput {
                expected_revision: params.expected_revision,
                custom_title: params.custom_title,
                archived: params.archived,
                model_override: params.model_override,
                provider_override: params.provider_override,
                tags: params.tags,
            },
        )
        .await
        .map_err(map_store_error)?;

    let _ = store
        .record_activity_event(
            owner,
            "session_meta.updated",
            Some(&updated.session_id),
            &format!(
                "Updated session metadata for {} (revision {})",
                updated.session_id, updated.revision
            ),
            None,
            None,
            None,
        )
        .await;
    info!(
        owner = owner.key(),
        session_id = updated.session_id,
        revision = updated.revision,
        "workspace/session_meta_update succeeded"
    );
    serde_json::to_value(updated).map_err(|e| AcpError::internal_error().data(e.to_string()))
}

async fn handle_session_meta_bulk_archive(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: BulkArchiveParams = serde_json::from_value(request.params().clone())
        .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?;
    let store = web_store(state).await?;
    let outcomes = store
        .bulk_set_session_archived(owner, &params.session_ids, params.archived)
        .await
        .map_err(map_store_error)?;
    let ok_count = outcomes.iter().filter(|o| o.ok).count();
    let _ = store
        .record_activity_event(
            owner,
            if params.archived {
                "session_meta.bulk_archived"
            } else {
                "session_meta.bulk_unarchived"
            },
            None,
            &format!(
                "{} {ok_count}/{} sessions",
                if params.archived {
                    "Archived"
                } else {
                    "Unarchived"
                },
                outcomes.len()
            ),
            None,
            None,
            None,
        )
        .await;
    info!(
        owner = owner.key(),
        archived = params.archived,
        ok_count,
        total = outcomes.len(),
        "workspace/session_meta_bulk_archive succeeded"
    );
    Ok(serde_json::json!({
        "outcomes": outcomes,
    }))
}

async fn handle_activity_list(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: ActivityListParams = if request.params().is_null() {
        ActivityListParams::default()
    } else {
        serde_json::from_value(request.params().clone())
            .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?
    };
    let store = web_store(state).await?;
    let items = store
        .list_activity_events(owner, params.limit.unwrap_or(DEFAULT_ACTIVITY_LIMIT))
        .await
        .map_err(map_store_error)?;
    let usage = if params.include_usage_summary {
        Some(
            store
                .summarize_usage(owner)
                .await
                .map_err(map_store_error)?,
        )
    } else {
        None
    };
    Ok(serde_json::json!({
        "items": items,
        "usage": usage,
    }))
}
