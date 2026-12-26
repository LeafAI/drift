//! ACP extension methods for typed, owner-scoped Drift Web persistence backed
//! by pure-Rust SQLite (`turso`) at `<data_root>/web.sqlite3`:
//! - `_cc.leafai/workspace/capabilities`
//! - `_cc.leafai/workspace/settings_get`
//! - `_cc.leafai/workspace/settings_save`
//! - `_cc.leafai/workspace/session_meta_list`
//! - `_cc.leafai/workspace/session_meta_update`
//! - `_cc.leafai/workspace/session_meta_bulk_archive`
//! - `_cc.leafai/workspace/activity_list`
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
    CreateScheduleInput, OwnerScope, SaveOwnerSettingsInput, UpdateScheduleInput,
    UpsertSessionMetaInput, WEB_SCHEMA_VERSION, WebStore, WebStoreError,
};
use serde::Deserialize;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::acp_server::{ConnectionEpoch, ServerState};

pub(crate) const WORKSPACE_CAPABILITIES_METHOD: &str = "_cc.leafai/workspace/capabilities";
pub(crate) const WORKSPACE_SETTINGS_GET_METHOD: &str = "_cc.leafai/workspace/settings_get";
pub(crate) const WORKSPACE_SETTINGS_SAVE_METHOD: &str = "_cc.leafai/workspace/settings_save";
pub(crate) const WORKSPACE_SESSION_META_LIST_METHOD: &str =
    "_cc.leafai/workspace/session_meta_list";
pub(crate) const WORKSPACE_SESSION_META_UPDATE_METHOD: &str =
    "_cc.leafai/workspace/session_meta_update";
pub(crate) const WORKSPACE_SESSION_META_BULK_ARCHIVE_METHOD: &str =
    "_cc.leafai/workspace/session_meta_bulk_archive";
pub(crate) const WORKSPACE_ACTIVITY_LIST_METHOD: &str = "_cc.leafai/workspace/activity_list";
pub(crate) const WORKSPACE_SCHEDULE_LIST_METHOD: &str = "_cc.leafai/workspace/schedule_list";
pub(crate) const WORKSPACE_SCHEDULE_CREATE_METHOD: &str = "_cc.leafai/workspace/schedule_create";
pub(crate) const WORKSPACE_SCHEDULE_UPDATE_METHOD: &str = "_cc.leafai/workspace/schedule_update";
pub(crate) const WORKSPACE_SCHEDULE_TRIGGER_METHOD: &str = "_cc.leafai/workspace/schedule_trigger";
pub(crate) const WORKSPACE_SCHEDULE_RUNS_LIST_METHOD: &str =
    "_cc.leafai/workspace/schedule_runs_list";
pub(crate) const WORKSPACE_SCHEDULE_RECOVER_METHOD: &str = "_cc.leafai/workspace/schedule_recover";
pub(crate) const WORKSPACE_DELEGATION_LIST_METHOD: &str = "_cc.leafai/workspace/delegation_list";
pub(crate) const WORKSPACE_DELEGATION_CREATE_METHOD: &str =
    "_cc.leafai/workspace/delegation_create";
pub(crate) const WORKSPACE_DELEGATION_UPDATE_STATUS_METHOD: &str =
    "_cc.leafai/workspace/delegation_update_status";
pub(crate) const WORKSPACE_DELEGATION_RETRY_METHOD: &str = "_cc.leafai/workspace/delegation_retry";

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

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleListParams {
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleCreateParams {
    name: String,
    target_mode: String,
    #[serde(default)]
    target_session_id: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
    kind: String,
    expression: String,
    timezone: String,
    #[serde(default)]
    next_run_at: Option<String>,
    #[serde(default)]
    misfire_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleUpdateParams {
    id: String,
    #[serde(default)]
    expected_revision: Option<u64>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    expression: Option<String>,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    next_run_at: Option<Option<String>>,
    #[serde(default)]
    last_run_at: Option<Option<String>>,
    #[serde(default)]
    misfire_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleTriggerParams {
    schedule_id: String,
    occurrence_key: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleRunsListParams {
    #[serde(default)]
    schedule_id: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DelegationListParams {
    #[serde(default)]
    parent_session_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DelegationCreateParams {
    request_id: String,
    parent_session_id: String,
    #[serde(default)]
    target_session_id: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    summary: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DelegationUpdateStatusParams {
    id: String,
    status: String,
    #[serde(default)]
    target_session_id: Option<String>,
    #[serde(default)]
    summary: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DelegationRetryParams {
    id: String,
    request_id: String,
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
            | WORKSPACE_SCHEDULE_LIST_METHOD
            | WORKSPACE_SCHEDULE_CREATE_METHOD
            | WORKSPACE_SCHEDULE_UPDATE_METHOD
            | WORKSPACE_SCHEDULE_TRIGGER_METHOD
            | WORKSPACE_SCHEDULE_RUNS_LIST_METHOD
            | WORKSPACE_SCHEDULE_RECOVER_METHOD
            | WORKSPACE_DELEGATION_LIST_METHOD
            | WORKSPACE_DELEGATION_CREATE_METHOD
            | WORKSPACE_DELEGATION_UPDATE_STATUS_METHOD
            | WORKSPACE_DELEGATION_RETRY_METHOD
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
        WORKSPACE_SCHEDULE_LIST_METHOD => handle_schedule_list(state, request, &owner).await,
        WORKSPACE_SCHEDULE_CREATE_METHOD => handle_schedule_create(state, request, &owner).await,
        WORKSPACE_SCHEDULE_UPDATE_METHOD => handle_schedule_update(state, request, &owner).await,
        WORKSPACE_SCHEDULE_TRIGGER_METHOD => handle_schedule_trigger(state, request, &owner).await,
        WORKSPACE_SCHEDULE_RUNS_LIST_METHOD => {
            handle_schedule_runs_list(state, request, &owner).await
        }
        WORKSPACE_SCHEDULE_RECOVER_METHOD => handle_schedule_recover(state, &owner).await,
        WORKSPACE_DELEGATION_LIST_METHOD => handle_delegation_list(state, request, &owner).await,
        WORKSPACE_DELEGATION_CREATE_METHOD => {
            handle_delegation_create(state, request, &owner).await
        }
        WORKSPACE_DELEGATION_UPDATE_STATUS_METHOD => {
            handle_delegation_update_status(state, request, &owner).await
        }
        WORKSPACE_DELEGATION_RETRY_METHOD => handle_delegation_retry(state, request, &owner).await,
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
        WebStoreError::InvalidInput(_) | WebStoreError::NotFound(_) => AcpError::invalid_params()
            .data(serde_json::json!({
                "code": "invalid_input",
                "message": err.to_string(),
            })),
        WebStoreError::Conflict { expected_revision, current_revision } => {
            AcpError::invalid_params().data(serde_json::json!({
                "code": "conflict",
                "message": format!(
                    "revision conflict: expected {expected_revision}, current {current_revision}"
                ),
                "expectedRevision": expected_revision,
                "currentRevision": current_revision,
            }))
        }
        WebStoreError::Unauthorized(_) => AcpError::new(-32001, err.to_string()),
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
            WORKSPACE_SCHEDULE_LIST_METHOD,
            WORKSPACE_SCHEDULE_CREATE_METHOD,
            WORKSPACE_SCHEDULE_UPDATE_METHOD,
            WORKSPACE_SCHEDULE_TRIGGER_METHOD,
            WORKSPACE_SCHEDULE_RUNS_LIST_METHOD,
            WORKSPACE_SCHEDULE_RECOVER_METHOD,
            WORKSPACE_DELEGATION_LIST_METHOD,
            WORKSPACE_DELEGATION_CREATE_METHOD,
            WORKSPACE_DELEGATION_UPDATE_STATUS_METHOD,
            WORKSPACE_DELEGATION_RETRY_METHOD,
        ],
    }))
}

async fn handle_settings_get(
    state: &ServerState,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let store = web_store(state).await?;
    let settings = store.get_owner_settings(owner).await.map_err(map_store_error)?;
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
        "_cc.leafai/workspace/settings_save succeeded"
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
        "_cc.leafai/workspace/session_meta_update succeeded"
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
                if params.archived { "Archived" } else { "Unarchived" },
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
        "_cc.leafai/workspace/session_meta_bulk_archive succeeded"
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
        Some(store.summarize_usage(owner).await.map_err(map_store_error)?)
    } else {
        None
    };
    Ok(serde_json::json!({
        "items": items,
        "usage": usage,
    }))
}

async fn handle_schedule_list(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: ScheduleListParams = if request.params().is_null() {
        ScheduleListParams::default()
    } else {
        serde_json::from_value(request.params().clone())
            .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?
    };
    let store = web_store(state).await?;
    let items =
        store.list_schedules(owner, params.limit.unwrap_or(100)).await.map_err(map_store_error)?;
    Ok(serde_json::json!({ "items": items }))
}

async fn handle_schedule_create(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: ScheduleCreateParams = serde_json::from_value(request.params().clone())
        .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?;
    let store = web_store(state).await?;
    let created = store
        .create_schedule(
            owner,
            CreateScheduleInput {
                name: params.name,
                target_mode: params.target_mode,
                target_session_id: params.target_session_id,
                project_id: params.project_id,
                kind: params.kind,
                expression: params.expression,
                timezone: params.timezone,
                next_run_at: params.next_run_at,
                misfire_policy: params.misfire_policy,
            },
        )
        .await
        .map_err(map_store_error)?;
    let _ = store
        .record_activity_event(
            owner,
            "schedule.created",
            Some(&created.id),
            &format!("Created schedule {}", created.name),
            None,
            None,
            None,
        )
        .await;
    info!(
        owner = owner.key(),
        schedule_id = created.id,
        "_cc.leafai/workspace/schedule_create succeeded"
    );
    serde_json::to_value(created).map_err(|e| AcpError::internal_error().data(e.to_string()))
}

async fn handle_schedule_update(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: ScheduleUpdateParams = serde_json::from_value(request.params().clone())
        .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?;
    let store = web_store(state).await?;
    let updated = store
        .update_schedule(
            owner,
            &params.id,
            UpdateScheduleInput {
                expected_revision: params.expected_revision,
                name: params.name,
                expression: params.expression,
                timezone: params.timezone,
                status: params.status,
                next_run_at: params.next_run_at,
                last_run_at: params.last_run_at,
                misfire_policy: params.misfire_policy,
            },
        )
        .await
        .map_err(map_store_error)?;
    let _ = store
        .record_activity_event(
            owner,
            "schedule.updated",
            Some(&updated.id),
            &format!(
                "Updated schedule {} (status {}, revision {})",
                updated.name, updated.status, updated.revision
            ),
            None,
            None,
            None,
        )
        .await;
    info!(
        owner = owner.key(),
        schedule_id = updated.id,
        status = updated.status,
        revision = updated.revision,
        "_cc.leafai/workspace/schedule_update succeeded"
    );
    serde_json::to_value(updated).map_err(|e| AcpError::internal_error().data(e.to_string()))
}

async fn handle_schedule_trigger(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: ScheduleTriggerParams = serde_json::from_value(request.params().clone())
        .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?;
    let store = web_store(state).await?;
    let (run, inserted) = store
        .record_schedule_run_intent(owner, &params.schedule_id, &params.occurrence_key)
        .await
        .map_err(map_store_error)?;
    if inserted {
        let _ = store
            .record_activity_event(
                owner,
                "schedule.triggered",
                Some(&run.schedule_id),
                &format!(
                    "Recorded schedule run intent {} for occurrence {}",
                    run.id, run.occurrence_key
                ),
                None,
                None,
                None,
            )
            .await;
    }
    Ok(serde_json::json!({
        "run": run,
        "inserted": inserted,
    }))
}

async fn handle_schedule_runs_list(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: ScheduleRunsListParams = if request.params().is_null() {
        ScheduleRunsListParams::default()
    } else {
        serde_json::from_value(request.params().clone())
            .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?
    };
    let store = web_store(state).await?;
    let items = store
        .list_schedule_runs(owner, params.schedule_id.as_deref(), params.limit.unwrap_or(100))
        .await
        .map_err(map_store_error)?;
    Ok(serde_json::json!({ "items": items }))
}

async fn handle_schedule_recover(
    state: &ServerState,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let store = web_store(state).await?;
    let recovered =
        store.recover_interrupted_schedule_runs(owner).await.map_err(map_store_error)?;
    if recovered > 0 {
        let _ = store
            .record_activity_event(
                owner,
                "schedule.recovered",
                None,
                &format!("Marked {recovered} interrupted schedule runs as unknown"),
                None,
                None,
                None,
            )
            .await;
    }
    Ok(serde_json::json!({ "recoveredUnknown": recovered }))
}

async fn handle_delegation_list(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: DelegationListParams = if request.params().is_null() {
        DelegationListParams::default()
    } else {
        serde_json::from_value(request.params().clone())
            .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?
    };
    let store = web_store(state).await?;
    let items = store
        .list_delegation_intents(
            owner,
            params.parent_session_id.as_deref(),
            params.status.as_deref(),
            params.limit.unwrap_or(100),
        )
        .await
        .map_err(map_store_error)?;
    Ok(serde_json::json!({ "items": items }))
}

async fn handle_delegation_create(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: DelegationCreateParams = serde_json::from_value(request.params().clone())
        .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?;
    let store = web_store(state).await?;
    let (intent, inserted) = store
        .record_delegation_intent(
            owner,
            &params.request_id,
            &params.parent_session_id,
            params.target_session_id.as_deref(),
            params.project_id.as_deref(),
            params.summary.as_deref(),
        )
        .await
        .map_err(map_store_error)?;
    if inserted {
        let _ = store
            .record_activity_event(
                owner,
                "delegation.created",
                Some(&intent.id),
                &format!(
                    "Queued delegation intent {} for parent {}",
                    intent.id, intent.parent_session_id
                ),
                None,
                None,
                None,
            )
            .await;
    }
    Ok(serde_json::json!({
        "intent": intent,
        "inserted": inserted,
    }))
}

async fn handle_delegation_update_status(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: DelegationUpdateStatusParams = serde_json::from_value(request.params().clone())
        .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?;
    let store = web_store(state).await?;
    let updated = store
        .update_delegation_intent_status(
            owner,
            &params.id,
            &params.status,
            params.target_session_id.as_deref(),
            params.summary.as_deref(),
        )
        .await
        .map_err(map_store_error)?;
    let _ = store
        .record_activity_event(
            owner,
            "delegation.updated",
            Some(&updated.id),
            &format!("Delegation {} transitioned to {}", updated.id, updated.status),
            None,
            None,
            None,
        )
        .await;
    serde_json::to_value(updated).map_err(|e| AcpError::internal_error().data(e.to_string()))
}

async fn handle_delegation_retry(
    state: &ServerState,
    request: UntypedMessage,
    owner: &OwnerScope,
) -> Result<serde_json::Value, AcpError> {
    let params: DelegationRetryParams = serde_json::from_value(request.params().clone())
        .map_err(|e| AcpError::invalid_params().data(format!("invalid params: {e}")))?;
    let store = web_store(state).await?;
    let (intent, inserted) = store
        .retry_delegation_intent(owner, &params.id, &params.request_id)
        .await
        .map_err(map_store_error)?;
    if inserted {
        let _ = store
            .record_activity_event(
                owner,
                "delegation.retried",
                Some(&intent.id),
                &format!(
                    "Queued retry attempt {} for delegation {} (from {})",
                    intent.attempt, intent.id, params.id
                ),
                None,
                None,
                None,
            )
            .await;
    }
    Ok(serde_json::json!({
        "intent": intent,
        "inserted": inserted,
    }))
}
