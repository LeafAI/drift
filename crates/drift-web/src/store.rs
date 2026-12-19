//! Pure-Rust SQLite-compatible persistent workspace backend for Drift Web (via `turso`).
//!
//! Stores owner-scoped workspace metadata at `<data_root>/web.sqlite3`:
//! - Owner preferences (with optimistic revision guards & unknown-key preservation)
//! - Session display metadata (custom title, archive flag, optional model/provider override)
//! - Schedule definitions and idempotent run intents (deduplicated by `occurrence_key`)
//! - Delegation intents (deduplicated by `request_id`)
//! - Bounded, redacted activity and usage events (preserving unknown usage/cost as `NULL`)
//!
//! Transcripts, canonical configuration, secrets, and live connection state stay in
//! their existing authoritative stores. All operations require an explicit [`OwnerScope`]
//! derived from the authenticated connection, never from client input.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Mutex;
use turso::{Builder, Connection, Database, Value};
use uuid::Uuid;

/// Default database filename under the Drift data root (`~/.drift/web.sqlite3`).
pub const DEFAULT_WEB_DB_FILE: &str = "web.sqlite3";

/// Current version of the `web.sqlite3` schema.
pub const WEB_SCHEMA_VERSION: u32 = 1;

/// Reserved owner key used exclusively for the local unauthenticated host scope.
pub const HOST_OWNER_KEY: &str = "__host__";

/// Default maximum number of activity events retained per owner.
pub const DEFAULT_ACTIVITY_RETENTION: i64 = 5_000;

/// Authenticated caller scope used to partition every query and mutation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum OwnerScope {
    /// Local unauthenticated host mode (distinct from any authenticated account).
    Host,
    /// Authenticated multi-user account username.
    User(String),
}

impl OwnerScope {
    /// Constructs an [`OwnerScope`] from ACP's `epoch.owner()` representation.
    pub fn from_authenticated(owner: Option<&str>) -> Result<Self, WebStoreError> {
        match owner {
            None => Ok(Self::Host),
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed == HOST_OWNER_KEY {
                    return Err(WebStoreError::InvalidInput(format!(
                        "invalid authenticated owner identifier: {raw:?}"
                    )));
                }
                Ok(Self::User(trimmed.to_string()))
            }
        }
    }

    /// Returns the canonical database partition key.
    pub fn key(&self) -> &str {
        match self {
            Self::Host => HOST_OWNER_KEY,
            Self::User(name) => name.as_str(),
        }
    }

    /// Returns `true` if this is the local host scope.
    pub fn is_host(&self) -> bool {
        matches!(self, Self::Host)
    }
}

/// Structured errors returned by [`WebStore`].
#[derive(Debug, Error)]
pub enum WebStoreError {
    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("revision conflict: expected r{expected_revision}, current is r{current_revision}")]
    Conflict { expected_revision: u64, current_revision: u64 },

    #[error(
        "database schema version {found} is newer than supported version {supported}; file preserved"
    )]
    IncompatibleVersion { found: u32, supported: u32 },

    #[error("database is corrupt or unreadable: {0}")]
    Corrupt(String),

    #[error("database is read-only: {0}")]
    ReadOnly(String),

    #[error("database is full: {0}")]
    DatabaseFull(String),

    #[error("database is busy or locked: {0}")]
    Busy(String),

    #[error("unauthorized: {0}")]
    Unauthorized(String),

    #[error("record not found: {0}")]
    NotFound(String),

    #[error("database error: {0}")]
    Database(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl From<turso::Error> for WebStoreError {
    fn from(err: turso::Error) -> Self {
        match err {
            turso::Error::Busy(m) | turso::Error::BusySnapshot(m) => Self::Busy(m),
            turso::Error::Readonly(m) => Self::ReadOnly(m),
            turso::Error::DatabaseFull(m) => Self::DatabaseFull(m),
            turso::Error::NotAdb(m) | turso::Error::Corrupt(m) => Self::Corrupt(m),
            other => Self::Database(other.to_string()),
        }
    }
}

/// Owner-scoped workspace preferences stored in `owner_settings`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OwnerSettings {
    pub owner_key: String,
    pub revision: u64,
    pub default_thinking_effort: String,
    pub session_idle_timeout_sec: u64,
    pub explicit_approval_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_default_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_default_model: Option<String>,
    /// Unknown configuration keys preserved across saves.
    #[serde(default)]
    pub extra: BTreeMap<String, serde_json::Value>,
    pub updated_at: DateTime<Utc>,
}

impl OwnerSettings {
    pub fn defaults_for(owner: &OwnerScope) -> Self {
        Self {
            owner_key: owner.key().to_string(),
            revision: 0,
            default_thinking_effort: "medium".to_string(),
            session_idle_timeout_sec: 900,
            explicit_approval_required: true,
            project_default_provider: None,
            project_default_model: None,
            extra: BTreeMap::new(),
            updated_at: Utc::now(),
        }
    }
}

/// Patch input for saving owner settings with optimistic concurrency.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveOwnerSettingsInput {
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub default_thinking_effort: Option<String>,
    #[serde(default)]
    pub session_idle_timeout_sec: Option<u64>,
    #[serde(default)]
    pub explicit_approval_required: Option<bool>,
    #[serde(default)]
    pub project_default_provider: Option<Option<String>>,
    #[serde(default)]
    pub project_default_model: Option<Option<String>>,
    #[serde(default)]
    pub extra: Option<BTreeMap<String, serde_json::Value>>,
}

/// Durable Web session display metadata (never duplicates transcripts).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionMetaRecord {
    pub owner_key: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_title: Option<String>,
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_override: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub revision: u64,
    pub updated_at: DateTime<Utc>,
}

/// Patch input for upserting session display metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertSessionMetaInput {
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub custom_title: Option<Option<String>>,
    #[serde(default)]
    pub archived: Option<bool>,
    #[serde(default)]
    pub model_override: Option<Option<String>>,
    #[serde(default)]
    pub provider_override: Option<Option<String>>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

/// Per-item outcome for bulk session metadata mutations.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BulkItemOutcome {
    pub id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Persisted schedule definition (execution owned by Batch 04).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRecord {
    pub id: String,
    pub owner_key: String,
    pub name: String,
    pub target_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub kind: String,
    pub expression: String,
    pub timezone: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<String>,
    pub misfire_policy: String,
    pub revision: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Input for creating a schedule record.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateScheduleInput {
    pub name: String,
    pub target_mode: String,
    #[serde(default)]
    pub target_session_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    pub kind: String,
    pub expression: String,
    pub timezone: String,
    #[serde(default)]
    pub next_run_at: Option<String>,
    #[serde(default)]
    pub misfire_policy: Option<String>,
}

/// Persisted schedule run attempt (deduplicated by `occurrence_key`).
/// Partial update for an existing schedule definition.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateScheduleInput {
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub expression: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub next_run_at: Option<Option<String>>,
    #[serde(default)]
    pub last_run_at: Option<Option<String>>,
    #[serde(default)]
    pub misfire_policy: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRunRecord {
    pub id: String,
    pub owner_key: String,
    pub schedule_id: String,
    pub occurrence_key: String,
    pub status: String,
    pub attempt: u64,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Persisted delegation intent (deduplicated by `request_id`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DelegationIntentRecord {
    pub id: String,
    pub owner_key: String,
    pub request_id: String,
    pub parent_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub status: String,
    pub attempt: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Bounded activity event (no credentials, raw prompts, or provider responses).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ActivityEvent {
    pub id: i64,
    pub owner_key: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    pub created_at: DateTime<Utc>,
}

/// Aggregated owner-scoped usage summary. Unknown values stay `None` (never coerced to 0).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    pub owner_key: String,
    pub event_count: i64,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
}

/// Redacts common secret patterns from audit summaries before writing to SQLite.
pub fn redact_audit_text(input: &str) -> String {
    let mut out = input.to_string();
    if let Ok(re) = regex::Regex::new(r"(?i)(bearer\s+)[a-zA-Z0-9._\-]+") {
        out = re.replace_all(&out, "${1}[REDACTED]").into_owned();
    }
    if let Ok(re) = regex::Regex::new(r"sk-[a-zA-Z0-9_\-]{8,}") {
        out = re.replace_all(&out, "[REDACTED_KEY]").into_owned();
    }
    if let Ok(re) = regex::Regex::new(
        r"(?i)(api[_-]?key|token|secret|password|authorization)\s*[:=]\s*[^\s,;]+",
    ) {
        out = re.replace_all(&out, "${1}=[REDACTED]").into_owned();
    }
    if out.len() > 1000 {
        out.truncate(1000);
    }
    out
}

#[cfg(unix)]
fn set_private_mode(path: &Path, is_dir: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if is_dir { 0o700 } else { 0o600 };
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_private_mode(_path: &Path, _is_dir: bool) {}

fn parse_ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn val_text(v: Value) -> String {
    match v {
        Value::Text(s) => s,
        Value::Integer(n) => n.to_string(),
        Value::Real(r) => r.to_string(),
        Value::Null => String::new(),
        Value::Blob(_) => String::new(),
    }
}

fn val_opt_text(v: Value) -> Option<String> {
    match v {
        Value::Null => None,
        other => Some(val_text(other)),
    }
}

fn val_i64(v: Value) -> i64 {
    match v {
        Value::Integer(n) => n,
        Value::Real(r) => r as i64,
        _ => 0,
    }
}

fn val_opt_i64(v: Value) -> Option<i64> {
    match v {
        Value::Integer(n) => Some(n),
        Value::Real(r) => Some(r as i64),
        _ => None,
    }
}

fn val_opt_f64(v: Value) -> Option<f64> {
    match v {
        Value::Real(r) => Some(r),
        Value::Integer(n) => Some(n as f64),
        _ => None,
    }
}

fn compute_next_run_at(
    kind: &str,
    expr: &str,
    now: DateTime<Utc>,
) -> Result<Option<String>, WebStoreError> {
    match kind {
        "once" | "one_time" => {
            if let Ok(dt) = DateTime::parse_from_rfc3339(expr) {
                Ok(Some(dt.with_timezone(&Utc).to_rfc3339()))
            } else {
                Ok(None)
            }
        }
        "interval" => {
            let numeric = expr.strip_suffix('s').unwrap_or(expr);
            let secs = numeric.parse::<u64>().map_err(|_| {
                WebStoreError::InvalidInput(format!("invalid interval expression: {expr}"))
            })?;
            Ok(Some((now + chrono::Duration::seconds(secs as i64)).to_rfc3339()))
        }
        "calendar" | "cron" => Ok(None),
        _ => Ok(None),
    }
}

fn opt_text_param(v: Option<&str>) -> Value {
    match v {
        Some(s) => Value::Text(s.to_string()),
        None => Value::Null,
    }
}

fn opt_i64_param(v: Option<i64>) -> Value {
    match v {
        Some(n) => Value::Integer(n),
        None => Value::Null,
    }
}

fn opt_f64_param(v: Option<f64>) -> Value {
    match v {
        Some(n) => Value::Real(n),
        None => Value::Null,
    }
}

const MIGRATION_V1_STMTS: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS owner_settings (
        owner_key TEXT PRIMARY KEY,
        revision INTEGER NOT NULL DEFAULT 1,
        default_thinking_effort TEXT NOT NULL DEFAULT 'medium',
        session_idle_timeout_sec INTEGER NOT NULL DEFAULT 900,
        explicit_approval_required INTEGER NOT NULL DEFAULT 1,
        project_default_provider TEXT,
        project_default_model TEXT,
        extra_json TEXT NOT NULL DEFAULT '{}',
        updated_at TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS session_meta (
        owner_key TEXT NOT NULL,
        session_id TEXT NOT NULL,
        custom_title TEXT,
        archived INTEGER NOT NULL DEFAULT 0,
        archived_at TEXT,
        model_override TEXT,
        provider_override TEXT,
        tags_json TEXT NOT NULL DEFAULT '[]',
        revision INTEGER NOT NULL DEFAULT 1,
        updated_at TEXT NOT NULL,
        PRIMARY KEY (owner_key, session_id)
    )",
    "CREATE INDEX IF NOT EXISTS idx_session_meta_owner_archived
        ON session_meta (owner_key, archived, updated_at DESC)",
    "CREATE TABLE IF NOT EXISTS schedules (
        id TEXT PRIMARY KEY,
        owner_key TEXT NOT NULL,
        name TEXT NOT NULL,
        target_mode TEXT NOT NULL,
        target_session_id TEXT,
        project_id TEXT,
        kind TEXT NOT NULL,
        expression TEXT NOT NULL,
        timezone TEXT NOT NULL,
        status TEXT NOT NULL,
        next_run_at TEXT,
        last_run_at TEXT,
        misfire_policy TEXT NOT NULL DEFAULT 'fire_once',
        revision INTEGER NOT NULL DEFAULT 1,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS idx_schedules_owner_due
        ON schedules (owner_key, status, next_run_at)",
    "CREATE TABLE IF NOT EXISTS schedule_runs (
        id TEXT PRIMARY KEY,
        owner_key TEXT NOT NULL,
        schedule_id TEXT NOT NULL,
        occurrence_key TEXT NOT NULL,
        status TEXT NOT NULL,
        attempt INTEGER NOT NULL DEFAULT 1,
        started_at TEXT NOT NULL,
        finished_at TEXT,
        detail TEXT,
        FOREIGN KEY (schedule_id) REFERENCES schedules(id) ON DELETE CASCADE,
        UNIQUE (owner_key, schedule_id, occurrence_key)
    )",
    "CREATE TABLE IF NOT EXISTS delegation_intents (
        id TEXT PRIMARY KEY,
        owner_key TEXT NOT NULL,
        request_id TEXT NOT NULL,
        parent_session_id TEXT NOT NULL,
        target_session_id TEXT,
        project_id TEXT,
        status TEXT NOT NULL,
        attempt INTEGER NOT NULL DEFAULT 1,
        summary TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE (owner_key, request_id)
    )",
    "CREATE INDEX IF NOT EXISTS idx_delegation_intents_owner_status
        ON delegation_intents (owner_key, status, updated_at DESC)",
    "CREATE TABLE IF NOT EXISTS activity_events (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        owner_key TEXT NOT NULL,
        kind TEXT NOT NULL,
        subject_id TEXT,
        summary TEXT NOT NULL,
        input_tokens INTEGER,
        output_tokens INTEGER,
        cost_usd REAL,
        created_at TEXT NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS idx_activity_events_owner_recent
        ON activity_events (owner_key, created_at DESC)",
];

/// Persistent workspace store backed by pure-Rust SQLite (`turso`).
pub struct WebStore {
    path: PathBuf,
    _db: Database,
    conn: Mutex<Connection>,
}

impl std::fmt::Debug for WebStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebStore").field("path", &self.path).finish()
    }
}

impl WebStore {
    /// Opens `<data_root>/web.sqlite3`, creating it with restrictive permissions if absent.
    pub async fn open_at_data_root(data_root: &Path) -> Result<Self, WebStoreError> {
        Self::open_path(data_root.join(DEFAULT_WEB_DB_FILE)).await
    }

    /// Opens a specific SQLite-compatible database path and applies transactional migrations.
    pub async fn open_path(path: impl Into<PathBuf>) -> Result<Self, WebStoreError> {
        let path = path.into();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
            set_private_mode(parent, true);
        }

        let path_str = path.to_string_lossy().into_owned();
        let db = Builder::new_local(&path_str).build().await?;
        let conn = db.connect()?;
        set_private_mode(&path, false);

        // Best-effort foreign key enforcement on the pure-Rust engine.
        let _ = conn.execute("PRAGMA foreign_keys = ON", ()).await;

        let store = Self { path, _db: db, conn: Mutex::new(conn) };
        store.migrate().await?;
        Ok(store)
    }

    /// Path to the backing database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Creates a consistent backup copy at `dest` with restrictive permissions.
    pub async fn backup_to(&self, dest: &Path) -> Result<(), WebStoreError> {
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
            set_private_mode(parent, true);
        }
        let guard = self.conn.lock().await;
        // Flush WAL frames into the main DB file before copying if supported.
        let _ = guard.execute("PRAGMA wal_checkpoint(TRUNCATE)", ()).await;
        fs::copy(&self.path, dest)?;
        set_private_mode(dest, false);
        Ok(())
    }

    /// Runs `PRAGMA integrity_check` if supported by the engine.
    pub async fn integrity_check(&self) -> Result<(), WebStoreError> {
        let guard = self.conn.lock().await;
        let mut rows = guard.query("PRAGMA integrity_check", ()).await?;
        if let Some(row) = rows.next().await? {
            let result = val_text(row.get_value(0)?);
            if !result.is_empty() && result.to_lowercase() != "ok" {
                return Err(WebStoreError::Corrupt(result));
            }
        }
        Ok(())
    }

    async fn migrate(&self) -> Result<(), WebStoreError> {
        let guard = self.conn.lock().await;
        guard.execute("BEGIN IMMEDIATE", ()).await?;
        let res = async {
            guard
                .execute(
                    "CREATE TABLE IF NOT EXISTS schema_migrations (
                        version INTEGER PRIMARY KEY,
                        applied_at TEXT NOT NULL,
                        description TEXT NOT NULL
                    )",
                    (),
                )
                .await?;

            let mut rows = guard
                .query("SELECT COALESCE(MAX(version), 0) FROM schema_migrations", ())
                .await?;
            let current_version = if let Some(row) = rows.next().await? {
                val_i64(row.get_value(0)?).max(0) as u32
            } else {
                0
            };
            drop(rows);

            if current_version > WEB_SCHEMA_VERSION {
                return Err(WebStoreError::IncompatibleVersion {
                    found: current_version,
                    supported: WEB_SCHEMA_VERSION,
                });
            }

            if current_version < 1 {
                for stmt in MIGRATION_V1_STMTS {
                    guard.execute(*stmt, ()).await?;
                }
                let now = Utc::now().to_rfc3339();
                guard
                    .execute(
                        "INSERT INTO schema_migrations (version, applied_at, description) VALUES (?1, ?2, ?3)",
                        vec![
                            Value::Integer(1),
                            Value::Text(now),
                            Value::Text(
                                "initial workspace metadata, schedules, delegation intents, and activity events"
                                    .to_string(),
                            ),
                        ],
                    )
                    .await?;
            }
            Ok(())
        }
        .await;

        match res {
            Ok(()) => {
                guard.execute("COMMIT", ()).await?;
                Ok(())
            }
            Err(err) => {
                let _ = guard.execute("ROLLBACK", ()).await;
                Err(err)
            }
        }
    }

    // -----------------------------------------------------------------------
    // Owner Settings
    // -----------------------------------------------------------------------

    /// Returns stored settings for `owner`, or defaults (revision 0) if none have been saved yet.
    pub async fn get_owner_settings(
        &self,
        owner: &OwnerScope,
    ) -> Result<OwnerSettings, WebStoreError> {
        let guard = self.conn.lock().await;
        Self::get_owner_settings_locked(&guard, owner).await
    }

    async fn get_owner_settings_locked(
        conn: &Connection,
        owner: &OwnerScope,
    ) -> Result<OwnerSettings, WebStoreError> {
        let mut rows = conn
            .query(
                "SELECT owner_key, revision, default_thinking_effort, session_idle_timeout_sec,
                        explicit_approval_required, project_default_provider, project_default_model,
                        extra_json, updated_at
                 FROM owner_settings
                 WHERE owner_key = ?1",
                vec![Value::Text(owner.key().to_string())],
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(OwnerSettings::defaults_for(owner));
        };
        let extra_raw = val_text(row.get_value(7)?);
        let extra: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&extra_raw).unwrap_or_default();
        Ok(OwnerSettings {
            owner_key: val_text(row.get_value(0)?),
            revision: val_i64(row.get_value(1)?).max(0) as u64,
            default_thinking_effort: val_text(row.get_value(2)?),
            session_idle_timeout_sec: val_i64(row.get_value(3)?).max(0) as u64,
            explicit_approval_required: val_i64(row.get_value(4)?) != 0,
            project_default_provider: val_opt_text(row.get_value(5)?),
            project_default_model: val_opt_text(row.get_value(6)?),
            extra,
            updated_at: parse_ts(&val_text(row.get_value(8)?)),
        })
    }

    /// Saves owner settings transactionally with optimistic revision checking and unknown-key preservation.
    pub async fn save_owner_settings(
        &self,
        owner: &OwnerScope,
        patch: SaveOwnerSettingsInput,
    ) -> Result<OwnerSettings, WebStoreError> {
        let guard = self.conn.lock().await;
        guard.execute("BEGIN IMMEDIATE", ()).await?;
        let res = async {
            let current = Self::get_owner_settings_locked(&guard, owner).await?;
            if let Some(expected) = patch.expected_revision
                && expected != current.revision
            {
                return Err(WebStoreError::Conflict {
                    expected_revision: expected,
                    current_revision: current.revision,
                });
            }

            let effort = patch.default_thinking_effort.unwrap_or(current.default_thinking_effort);
            if !matches!(effort.as_str(), "low" | "medium" | "high" | "max") {
                return Err(WebStoreError::InvalidInput(format!(
                    "unsupported defaultThinkingEffort: {effort:?}"
                )));
            }
            let timeout =
                patch.session_idle_timeout_sec.unwrap_or(current.session_idle_timeout_sec);
            if !(30..=86_400).contains(&timeout) {
                return Err(WebStoreError::InvalidInput(
                    "sessionIdleTimeoutSec must be between 30 and 86400".to_string(),
                ));
            }
            let explicit_approval =
                patch.explicit_approval_required.unwrap_or(current.explicit_approval_required);
            if !explicit_approval {
                return Err(WebStoreError::InvalidInput(
                    "explicitApprovalRequired cannot be disabled".to_string(),
                ));
            }

            let provider = match patch.project_default_provider {
                Some(v) => v,
                None => current.project_default_provider,
            };
            let model = match patch.project_default_model {
                Some(v) => v,
                None => current.project_default_model,
            };
            let mut extra = current.extra;
            if let Some(incoming_extra) = patch.extra {
                for (k, v) in incoming_extra {
                    extra.insert(k, v);
                }
            }
            let extra_json = serde_json::to_string(&extra)?;
            let next_rev = current.revision + 1;
            let now = Utc::now();
            let now_str = now.to_rfc3339();

            guard
                .execute(
                    "INSERT INTO owner_settings (
                        owner_key, revision, default_thinking_effort, session_idle_timeout_sec,
                        explicit_approval_required, project_default_provider, project_default_model,
                        extra_json, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                    ON CONFLICT(owner_key) DO UPDATE SET
                        revision = excluded.revision,
                        default_thinking_effort = excluded.default_thinking_effort,
                        session_idle_timeout_sec = excluded.session_idle_timeout_sec,
                        explicit_approval_required = excluded.explicit_approval_required,
                        project_default_provider = excluded.project_default_provider,
                        project_default_model = excluded.project_default_model,
                        extra_json = excluded.extra_json,
                        updated_at = excluded.updated_at",
                    vec![
                        Value::Text(owner.key().to_string()),
                        Value::Integer(next_rev as i64),
                        Value::Text(effort.clone()),
                        Value::Integer(timeout as i64),
                        Value::Integer(if explicit_approval { 1 } else { 0 }),
                        opt_text_param(provider.as_deref()),
                        opt_text_param(model.as_deref()),
                        Value::Text(extra_json),
                        Value::Text(now_str),
                    ],
                )
                .await?;

            Ok(OwnerSettings {
                owner_key: owner.key().to_string(),
                revision: next_rev,
                default_thinking_effort: effort,
                session_idle_timeout_sec: timeout,
                explicit_approval_required: explicit_approval,
                project_default_provider: provider,
                project_default_model: model,
                extra,
                updated_at: now,
            })
        }
        .await;

        match res {
            Ok(val) => {
                guard.execute("COMMIT", ()).await?;
                Ok(val)
            }
            Err(err) => {
                let _ = guard.execute("ROLLBACK", ()).await;
                Err(err)
            }
        }
    }

    // -----------------------------------------------------------------------
    // Session Display Metadata
    // -----------------------------------------------------------------------

    /// Reads display metadata for a single session owned by `owner`.
    pub async fn get_session_meta(
        &self,
        owner: &OwnerScope,
        session_id: &str,
    ) -> Result<Option<SessionMetaRecord>, WebStoreError> {
        let guard = self.conn.lock().await;
        Self::get_session_meta_locked(&guard, owner, session_id).await
    }

    async fn get_session_meta_locked(
        conn: &Connection,
        owner: &OwnerScope,
        session_id: &str,
    ) -> Result<Option<SessionMetaRecord>, WebStoreError> {
        let mut rows = conn
            .query(
                "SELECT owner_key, session_id, custom_title, archived, archived_at,
                        model_override, provider_override, tags_json, revision, updated_at
                 FROM session_meta
                 WHERE owner_key = ?1 AND session_id = ?2",
                vec![Value::Text(owner.key().to_string()), Value::Text(session_id.to_string())],
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(None);
        };
        Ok(Some(row_to_session_meta(&row)?))
    }

    /// Lists paginated session metadata strictly scoped to `owner`.
    pub async fn list_session_meta(
        &self,
        owner: &OwnerScope,
        archived: Option<bool>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<SessionMetaRecord>, WebStoreError> {
        let limit = limit.clamp(1, 500) as i64;
        let offset = offset as i64;
        let guard = self.conn.lock().await;
        let mut rows = match archived {
            Some(flag) => {
                guard
                    .query(
                        "SELECT owner_key, session_id, custom_title, archived, archived_at,
                                model_override, provider_override, tags_json, revision, updated_at
                         FROM session_meta
                         WHERE owner_key = ?1 AND archived = ?2
                         ORDER BY updated_at DESC
                         LIMIT ?3 OFFSET ?4",
                        vec![
                            Value::Text(owner.key().to_string()),
                            Value::Integer(if flag { 1 } else { 0 }),
                            Value::Integer(limit),
                            Value::Integer(offset),
                        ],
                    )
                    .await?
            }
            None => {
                guard
                    .query(
                        "SELECT owner_key, session_id, custom_title, archived, archived_at,
                                model_override, provider_override, tags_json, revision, updated_at
                         FROM session_meta
                         WHERE owner_key = ?1
                         ORDER BY updated_at DESC
                         LIMIT ?2 OFFSET ?3",
                        vec![
                            Value::Text(owner.key().to_string()),
                            Value::Integer(limit),
                            Value::Integer(offset),
                        ],
                    )
                    .await?
            }
        };
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(row_to_session_meta(&row)?);
        }
        Ok(out)
    }

    /// Creates or updates session metadata with optimistic revision guard.
    pub async fn upsert_session_meta(
        &self,
        owner: &OwnerScope,
        session_id: &str,
        patch: UpsertSessionMetaInput,
    ) -> Result<SessionMetaRecord, WebStoreError> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Err(WebStoreError::InvalidInput("sessionId is required".to_string()));
        }
        let guard = self.conn.lock().await;
        guard.execute("BEGIN IMMEDIATE", ()).await?;
        let res = Self::upsert_session_meta_locked(&guard, owner, session_id, patch).await;
        match res {
            Ok(rec) => {
                guard.execute("COMMIT", ()).await?;
                Ok(rec)
            }
            Err(err) => {
                let _ = guard.execute("ROLLBACK", ()).await;
                Err(err)
            }
        }
    }

    async fn upsert_session_meta_locked(
        conn: &Connection,
        owner: &OwnerScope,
        session_id: &str,
        patch: UpsertSessionMetaInput,
    ) -> Result<SessionMetaRecord, WebStoreError> {
        let existing = Self::get_session_meta_locked(conn, owner, session_id).await?;
        let current_rev = existing.as_ref().map(|r| r.revision).unwrap_or(0);
        if let Some(expected) = patch.expected_revision
            && expected != current_rev
        {
            return Err(WebStoreError::Conflict {
                expected_revision: expected,
                current_revision: current_rev,
            });
        }

        let custom_title = match patch.custom_title {
            Some(v) => v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            None => existing.as_ref().and_then(|r| r.custom_title.clone()),
        };
        if let Some(ref t) = custom_title
            && t.len() > 200
        {
            return Err(WebStoreError::InvalidInput(
                "customTitle must not exceed 200 bytes".to_string(),
            ));
        }

        let archived =
            patch.archived.unwrap_or_else(|| existing.as_ref().is_some_and(|r| r.archived));
        let now = Utc::now();
        let archived_at = if archived {
            existing.as_ref().and_then(|r| r.archived_at).or(Some(now))
        } else {
            None
        };
        let model_override = match patch.model_override {
            Some(v) => v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            None => existing.as_ref().and_then(|r| r.model_override.clone()),
        };
        let provider_override = match patch.provider_override {
            Some(v) => v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            None => existing.as_ref().and_then(|r| r.provider_override.clone()),
        };
        let tags = patch
            .tags
            .unwrap_or_else(|| existing.as_ref().map(|r| r.tags.clone()).unwrap_or_default());
        let tags_json = serde_json::to_string(&tags)?;
        let next_rev = current_rev + 1;
        let now_str = now.to_rfc3339();
        let archived_at_str = archived_at.map(|dt| dt.to_rfc3339());

        conn.execute(
            "INSERT INTO session_meta (
                owner_key, session_id, custom_title, archived, archived_at,
                model_override, provider_override, tags_json, revision, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ON CONFLICT(owner_key, session_id) DO UPDATE SET
                custom_title = excluded.custom_title,
                archived = excluded.archived,
                archived_at = excluded.archived_at,
                model_override = excluded.model_override,
                provider_override = excluded.provider_override,
                tags_json = excluded.tags_json,
                revision = excluded.revision,
                updated_at = excluded.updated_at",
            vec![
                Value::Text(owner.key().to_string()),
                Value::Text(session_id.to_string()),
                opt_text_param(custom_title.as_deref()),
                Value::Integer(if archived { 1 } else { 0 }),
                opt_text_param(archived_at_str.as_deref()),
                opt_text_param(model_override.as_deref()),
                opt_text_param(provider_override.as_deref()),
                Value::Text(tags_json),
                Value::Integer(next_rev as i64),
                Value::Text(now_str),
            ],
        )
        .await?;

        Ok(SessionMetaRecord {
            owner_key: owner.key().to_string(),
            session_id: session_id.to_string(),
            custom_title,
            archived,
            archived_at,
            model_override,
            provider_override,
            tags,
            revision: next_rev,
            updated_at: now,
        })
    }

    /// Bulk-updates archive flags for `session_ids`, returning per-item outcomes.
    pub async fn bulk_set_session_archived(
        &self,
        owner: &OwnerScope,
        session_ids: &[String],
        archived: bool,
    ) -> Result<Vec<BulkItemOutcome>, WebStoreError> {
        let guard = self.conn.lock().await;
        guard.execute("BEGIN IMMEDIATE", ()).await?;
        let mut outcomes = Vec::with_capacity(session_ids.len());
        for id in session_ids {
            let trimmed = id.trim();
            if trimmed.is_empty() {
                outcomes.push(BulkItemOutcome {
                    id: id.clone(),
                    ok: false,
                    revision: None,
                    error: Some("sessionId is empty".to_string()),
                });
                continue;
            }
            match Self::upsert_session_meta_locked(
                &guard,
                owner,
                trimmed,
                UpsertSessionMetaInput { archived: Some(archived), ..Default::default() },
            )
            .await
            {
                Ok(rec) => outcomes.push(BulkItemOutcome {
                    id: trimmed.to_string(),
                    ok: true,
                    revision: Some(rec.revision),
                    error: None,
                }),
                Err(e) => outcomes.push(BulkItemOutcome {
                    id: trimmed.to_string(),
                    ok: false,
                    revision: None,
                    error: Some(e.to_string()),
                }),
            }
        }
        guard.execute("COMMIT", ()).await?;
        Ok(outcomes)
    }

    // -----------------------------------------------------------------------
    // Schedules & Idempotent Run Intents (Batch 04 boundary)
    // -----------------------------------------------------------------------

    pub async fn create_schedule(
        &self,
        owner: &OwnerScope,
        input: CreateScheduleInput,
    ) -> Result<ScheduleRecord, WebStoreError> {
        let name = input.name.trim();
        if name.is_empty() {
            return Err(WebStoreError::InvalidInput("schedule name is required".to_string()));
        }
        let kind = input.kind.trim().to_ascii_lowercase();
        if !matches!(kind.as_str(), "once" | "one_time" | "interval" | "calendar" | "cron") {
            return Err(WebStoreError::InvalidInput(format!("unsupported schedule kind: {kind}")));
        }
        let target_mode = input.target_mode.trim().to_ascii_lowercase();
        if !matches!(target_mode.as_str(), "existing_session" | "session" | "project_new_session") {
            return Err(WebStoreError::InvalidInput(format!(
                "unsupported schedule target_mode: {target_mode}"
            )));
        }
        let expr = input.expression.trim();
        if expr.is_empty() {
            return Err(WebStoreError::InvalidInput("schedule expression is required".to_string()));
        }
        let tz = input.timezone.trim();
        if tz.is_empty() {
            return Err(WebStoreError::InvalidInput("schedule timezone is required".to_string()));
        }
        let misfire = input
            .misfire_policy
            .unwrap_or_else(|| "fire_once".to_string())
            .trim()
            .to_ascii_lowercase();
        if !matches!(misfire.as_str(), "fire_once" | "skip" | "catch_up") {
            return Err(WebStoreError::InvalidInput(format!(
                "unsupported misfire policy: {misfire}"
            )));
        }
        if kind == "interval" {
            let numeric = expr.strip_suffix('s').unwrap_or(expr);
            let secs = numeric.parse::<u64>().map_err(|_| {
                WebStoreError::InvalidInput(format!("invalid interval expression: {expr}"))
            })?;
            if !(60..=86_400 * 30).contains(&secs) {
                return Err(WebStoreError::InvalidInput(
                    "interval must be between 60 and 2592000 seconds".to_string(),
                ));
            }
        }
        if matches!(kind.as_str(), "calendar" | "cron") {
            let fields = expr.split_whitespace().count();
            if !(5..=6).contains(&fields) {
                return Err(WebStoreError::InvalidInput(
                    "cron expression must have 5 or 6 fields".to_string(),
                ));
            }
        }
        let id = format!("sched-{}", Uuid::new_v4().simple());
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let computed_next_run = match input.next_run_at.clone() {
            Some(v) if !v.trim().is_empty() => Some(v),
            _ => compute_next_run_at(kind.as_str(), expr, now)?,
        };
        let guard = self.conn.lock().await;
        guard
            .execute(
                "INSERT INTO schedules (
                    id, owner_key, name, target_mode, target_session_id, project_id,
                    kind, expression, timezone, status, next_run_at, last_run_at,
                    misfire_policy, revision, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'running', ?10, NULL, ?11, 1, ?12, ?12)",
                vec![
                    Value::Text(id.clone()),
                    Value::Text(owner.key().to_string()),
                    Value::Text(name.to_string()),
                    Value::Text(input.target_mode.trim().to_string()),
                    opt_text_param(input.target_session_id.as_deref()),
                    opt_text_param(input.project_id.as_deref()),
                    Value::Text(input.kind.trim().to_string()),
                    Value::Text(input.expression.trim().to_string()),
                    Value::Text(input.timezone.trim().to_string()),
                    opt_text_param(computed_next_run.as_deref()),
                    Value::Text(misfire.clone()),
                    Value::Text(now_str),
                ],
            )
            .await?;

        Ok(ScheduleRecord {
            id,
            owner_key: owner.key().to_string(),
            name: name.to_string(),
            target_mode: input.target_mode.trim().to_string(),
            target_session_id: input.target_session_id,
            project_id: input.project_id,
            kind: input.kind.trim().to_string(),
            expression: input.expression.trim().to_string(),
            timezone: input.timezone.trim().to_string(),
            status: "running".to_string(),
            next_run_at: computed_next_run,
            last_run_at: None,
            misfire_policy: misfire,
            revision: 1,
            created_at: now,
            updated_at: now,
        })
    }

    pub async fn list_schedules(
        &self,
        owner: &OwnerScope,
        limit: usize,
    ) -> Result<Vec<ScheduleRecord>, WebStoreError> {
        let guard = self.conn.lock().await;
        let mut rows = guard
            .query(
                "SELECT id, owner_key, name, target_mode, target_session_id, project_id,
                        kind, expression, timezone, status, next_run_at, last_run_at,
                        misfire_policy, revision, created_at, updated_at
                 FROM schedules
                 WHERE owner_key = ?1
                 ORDER BY COALESCE(next_run_at, updated_at) ASC
                 LIMIT ?2",
                vec![
                    Value::Text(owner.key().to_string()),
                    Value::Integer(limit.clamp(1, 500) as i64),
                ],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(ScheduleRecord {
                id: val_text(row.get_value(0)?),
                owner_key: val_text(row.get_value(1)?),
                name: val_text(row.get_value(2)?),
                target_mode: val_text(row.get_value(3)?),
                target_session_id: val_opt_text(row.get_value(4)?),
                project_id: val_opt_text(row.get_value(5)?),
                kind: val_text(row.get_value(6)?),
                expression: val_text(row.get_value(7)?),
                timezone: val_text(row.get_value(8)?),
                status: val_text(row.get_value(9)?),
                next_run_at: val_opt_text(row.get_value(10)?),
                last_run_at: val_opt_text(row.get_value(11)?),
                misfire_policy: val_text(row.get_value(12)?),
                revision: val_i64(row.get_value(13)?).max(0) as u64,
                created_at: parse_ts(&val_text(row.get_value(14)?)),
                updated_at: parse_ts(&val_text(row.get_value(15)?)),
            });
        }
        Ok(out)
    }

    /// Commits a schedule execution intent before dispatch.
    ///
    /// Returns `(record, inserted)`. Repeating the same `(owner, schedule_id, occurrence_key)`
    /// returns the existing row with `inserted = false` so callers never double-dispatch.
    pub async fn record_schedule_run_intent(
        &self,
        owner: &OwnerScope,
        schedule_id: &str,
        occurrence_key: &str,
    ) -> Result<(ScheduleRunRecord, bool), WebStoreError> {
        let guard = self.conn.lock().await;
        guard.execute("BEGIN IMMEDIATE", ()).await?;
        let res = async {
            let mut exists = guard
                .query(
                    "SELECT id FROM schedules WHERE id = ?1 AND owner_key = ?2",
                    vec![
                        Value::Text(schedule_id.to_string()),
                        Value::Text(owner.key().to_string()),
                    ],
                )
                .await?;
            if exists.next().await?.is_none() {
                return Err(WebStoreError::NotFound(format!("schedule {schedule_id}")));
            }
            drop(exists);

            let mut existing = guard
                .query(
                    "SELECT id, owner_key, schedule_id, occurrence_key, status, attempt, started_at, finished_at, detail
                     FROM schedule_runs
                     WHERE owner_key = ?1 AND schedule_id = ?2 AND occurrence_key = ?3",
                    vec![
                        Value::Text(owner.key().to_string()),
                        Value::Text(schedule_id.to_string()),
                        Value::Text(occurrence_key.to_string()),
                    ],
                )
                .await?;
            if let Some(row) = existing.next().await? {
                return Ok((row_to_schedule_run(&row)?, false));
            }
            drop(existing);

            let id = format!("run-{}", Uuid::new_v4().simple());
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            guard
                .execute(
                    "INSERT INTO schedule_runs (id, owner_key, schedule_id, occurrence_key, status, attempt, started_at)
                     VALUES (?1, ?2, ?3, ?4, 'pending', 1, ?5)",
                    vec![
                        Value::Text(id.clone()),
                        Value::Text(owner.key().to_string()),
                        Value::Text(schedule_id.to_string()),
                        Value::Text(occurrence_key.to_string()),
                        Value::Text(now_str),
                    ],
                )
                .await?;
            Ok((
                ScheduleRunRecord {
                    id,
                    owner_key: owner.key().to_string(),
                    schedule_id: schedule_id.to_string(),
                    occurrence_key: occurrence_key.to_string(),
                    status: "pending".to_string(),
                    attempt: 1,
                    started_at: now,
                    finished_at: None,
                    detail: None,
                },
                true,
            ))
        }
        .await;

        match res {
            Ok(val) => {
                guard.execute("COMMIT", ()).await?;
                Ok(val)
            }
            Err(err) => {
                let _ = guard.execute("ROLLBACK", ()).await;
                Err(err)
            }
        }
    }

    // -----------------------------------------------------------------------
    // Delegation Intents (Batch 04 boundary)
    // -----------------------------------------------------------------------

    /// Commits a delegation intent before dispatch, deduplicated by `(owner, request_id)`.
    pub async fn record_delegation_intent(
        &self,
        owner: &OwnerScope,
        request_id: &str,
        parent_session_id: &str,
        target_session_id: Option<&str>,
        project_id: Option<&str>,
        summary: Option<&str>,
    ) -> Result<(DelegationIntentRecord, bool), WebStoreError> {
        let req_id = request_id.trim();
        if req_id.is_empty() {
            return Err(WebStoreError::InvalidInput("requestId is required".to_string()));
        }
        let redacted_summary = summary.map(redact_audit_text);
        let guard = self.conn.lock().await;
        guard.execute("BEGIN IMMEDIATE", ()).await?;
        let res = async {
            let mut existing = guard
                .query(
                    "SELECT id, owner_key, request_id, parent_session_id, target_session_id,
                            project_id, status, attempt, summary, created_at, updated_at
                     FROM delegation_intents
                     WHERE owner_key = ?1 AND request_id = ?2",
                    vec![Value::Text(owner.key().to_string()), Value::Text(req_id.to_string())],
                )
                .await?;
            if let Some(row) = existing.next().await? {
                return Ok((row_to_delegation_intent(&row)?, false));
            }
            drop(existing);

            let id = format!("del-{}", Uuid::new_v4().simple());
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            guard
                .execute(
                    "INSERT INTO delegation_intents (
                        id, owner_key, request_id, parent_session_id, target_session_id,
                        project_id, status, attempt, summary, created_at, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', 1, ?7, ?8, ?8)",
                    vec![
                        Value::Text(id.clone()),
                        Value::Text(owner.key().to_string()),
                        Value::Text(req_id.to_string()),
                        Value::Text(parent_session_id.to_string()),
                        opt_text_param(target_session_id),
                        opt_text_param(project_id),
                        opt_text_param(redacted_summary.as_deref()),
                        Value::Text(now_str),
                    ],
                )
                .await?;

            Ok((
                DelegationIntentRecord {
                    id,
                    owner_key: owner.key().to_string(),
                    request_id: req_id.to_string(),
                    parent_session_id: parent_session_id.to_string(),
                    target_session_id: target_session_id.map(str::to_string),
                    project_id: project_id.map(str::to_string),
                    status: "queued".to_string(),
                    attempt: 1,
                    summary: redacted_summary,
                    created_at: now,
                    updated_at: now,
                },
                true,
            ))
        }
        .await;

        match res {
            Ok(val) => {
                guard.execute("COMMIT", ()).await?;
                Ok(val)
            }
            Err(err) => {
                let _ = guard.execute("ROLLBACK", ()).await;
                Err(err)
            }
        }
    }

    pub async fn get_schedule(
        &self,
        owner: &OwnerScope,
        schedule_id: &str,
    ) -> Result<Option<ScheduleRecord>, WebStoreError> {
        let guard = self.conn.lock().await;
        Self::get_schedule_locked(&guard, owner, schedule_id).await
    }

    async fn get_schedule_locked(
        guard: &Connection,
        owner: &OwnerScope,
        schedule_id: &str,
    ) -> Result<Option<ScheduleRecord>, WebStoreError> {
        let mut rows = guard
            .query(
                "SELECT id, owner_key, name, target_mode, target_session_id, project_id,
                        kind, expression, timezone, status, next_run_at, last_run_at,
                        misfire_policy, revision, created_at, updated_at
                 FROM schedules
                 WHERE id = ?1 AND owner_key = ?2",
                vec![Value::Text(schedule_id.to_string()), Value::Text(owner.key().to_string())],
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(None);
        };
        Ok(Some(row_to_schedule(&row)?))
    }

    /// Updates a schedule with optimistic concurrency checking and validated status transitions.
    pub async fn update_schedule(
        &self,
        owner: &OwnerScope,
        schedule_id: &str,
        patch: UpdateScheduleInput,
    ) -> Result<ScheduleRecord, WebStoreError> {
        let guard = self.conn.lock().await;
        guard.execute("BEGIN IMMEDIATE", ()).await?;
        let res = async {
            let current = Self::get_schedule_locked(&guard, owner, schedule_id)
                .await?
                .ok_or_else(|| WebStoreError::NotFound(format!("schedule {schedule_id}")))?;

            if let Some(expected) = patch.expected_revision
                && current.revision != expected
            {
                return Err(WebStoreError::Conflict {
                    expected_revision: expected,
                    current_revision: current.revision,
                });
            }

            let name = match patch.name {
                Some(n) => {
                    let trimmed = n.trim().to_string();
                    if trimmed.is_empty() {
                        return Err(WebStoreError::InvalidInput(
                            "schedule name cannot be empty".to_string(),
                        ));
                    }
                    trimmed
                }
                None => current.name,
            };
            let expression = match patch.expression {
                Some(e) => {
                    let trimmed = e.trim().to_string();
                    if trimmed.is_empty() {
                        return Err(WebStoreError::InvalidInput(
                            "schedule expression cannot be empty".to_string(),
                        ));
                    }
                    trimmed
                }
                None => current.expression,
            };
            let timezone = match patch.timezone {
                Some(tz) => {
                    let trimmed = tz.trim().to_string();
                    if trimmed.is_empty() {
                        return Err(WebStoreError::InvalidInput(
                            "schedule timezone cannot be empty".to_string(),
                        ));
                    }
                    trimmed
                }
                None => current.timezone,
            };
            let status = match patch.status {
                Some(s) => {
                    let normalized = s.trim().to_ascii_lowercase();
                    if !matches!(normalized.as_str(), "running" | "paused" | "cancelled") {
                        return Err(WebStoreError::InvalidInput(format!(
                            "unsupported schedule status: {normalized}"
                        )));
                    }
                    if current.status == "cancelled" && normalized != "cancelled" {
                        return Err(WebStoreError::InvalidInput(
                            "cancelled schedules cannot be resumed".to_string(),
                        ));
                    }
                    normalized
                }
                None => current.status,
            };
            let misfire_policy = match patch.misfire_policy {
                Some(p) => {
                    let normalized = p.trim().to_ascii_lowercase();
                    if !matches!(normalized.as_str(), "fire_once" | "skip" | "catch_up") {
                        return Err(WebStoreError::InvalidInput(format!(
                            "unsupported misfire policy: {normalized}"
                        )));
                    }
                    normalized
                }
                None => current.misfire_policy,
            };
            let next_run_at = match patch.next_run_at {
                Some(v) => v,
                None => current.next_run_at,
            };
            let last_run_at = match patch.last_run_at {
                Some(v) => v,
                None => current.last_run_at,
            };

            let revision = current.revision + 1;
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            guard
                .execute(
                    "UPDATE schedules
                     SET name = ?1, expression = ?2, timezone = ?3, status = ?4,
                         next_run_at = ?5, last_run_at = ?6, misfire_policy = ?7,
                         revision = ?8, updated_at = ?9
                     WHERE id = ?10 AND owner_key = ?11",
                    vec![
                        Value::Text(name.clone()),
                        Value::Text(expression.clone()),
                        Value::Text(timezone.clone()),
                        Value::Text(status.clone()),
                        opt_text_param(next_run_at.as_deref()),
                        opt_text_param(last_run_at.as_deref()),
                        Value::Text(misfire_policy.clone()),
                        Value::Integer(revision as i64),
                        Value::Text(now_str),
                        Value::Text(schedule_id.to_string()),
                        Value::Text(owner.key().to_string()),
                    ],
                )
                .await?;

            Ok(ScheduleRecord {
                id: current.id,
                owner_key: current.owner_key,
                name,
                target_mode: current.target_mode,
                target_session_id: current.target_session_id,
                project_id: current.project_id,
                kind: current.kind,
                expression,
                timezone,
                status,
                next_run_at,
                last_run_at,
                misfire_policy,
                revision,
                created_at: current.created_at,
                updated_at: now,
            })
        }
        .await;

        match res {
            Ok(val) => {
                guard.execute("COMMIT", ()).await?;
                Ok(val)
            }
            Err(err) => {
                let _ = guard.execute("ROLLBACK", ()).await;
                Err(err)
            }
        }
    }

    pub async fn list_schedule_runs(
        &self,
        owner: &OwnerScope,
        schedule_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ScheduleRunRecord>, WebStoreError> {
        let limit = limit.clamp(1, 500) as i64;
        let guard = self.conn.lock().await;
        let mut rows = if let Some(sid) = schedule_id {
            guard
                .query(
                    "SELECT id, owner_key, schedule_id, occurrence_key, status, attempt,
                            started_at, finished_at, detail
                     FROM schedule_runs
                     WHERE owner_key = ?1 AND schedule_id = ?2
                     ORDER BY started_at DESC
                     LIMIT ?3",
                    vec![
                        Value::Text(owner.key().to_string()),
                        Value::Text(sid.to_string()),
                        Value::Integer(limit),
                    ],
                )
                .await?
        } else {
            guard
                .query(
                    "SELECT id, owner_key, schedule_id, occurrence_key, status, attempt,
                            started_at, finished_at, detail
                     FROM schedule_runs
                     WHERE owner_key = ?1
                     ORDER BY started_at DESC
                     LIMIT ?2",
                    vec![Value::Text(owner.key().to_string()), Value::Integer(limit)],
                )
                .await?
        };
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(row_to_schedule_run(&row)?);
        }
        Ok(out)
    }

    /// Updates the status of a schedule run record, setting `finished_at` on terminal states.
    pub async fn update_schedule_run_status(
        &self,
        owner: &OwnerScope,
        run_id: &str,
        status: &str,
        detail: Option<&str>,
    ) -> Result<ScheduleRunRecord, WebStoreError> {
        let status = status.trim().to_ascii_lowercase();
        if !matches!(
            status.as_str(),
            "pending" | "running" | "completed" | "failed" | "cancelled" | "unknown"
        ) {
            return Err(WebStoreError::InvalidInput(format!(
                "unsupported schedule run status: {status}"
            )));
        }
        let redacted_detail = detail.map(redact_audit_text);
        let is_terminal =
            matches!(status.as_str(), "completed" | "failed" | "cancelled" | "unknown");
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let finished_param = if is_terminal { Value::Text(now_str.clone()) } else { Value::Null };

        let guard = self.conn.lock().await;
        guard.execute("BEGIN IMMEDIATE", ()).await?;
        let res = async {
            let mut rows = guard
                .query(
                    "SELECT id, owner_key, schedule_id, occurrence_key, status, attempt,
                            started_at, finished_at, detail
                     FROM schedule_runs
                     WHERE id = ?1 AND owner_key = ?2",
                    vec![Value::Text(run_id.to_string()), Value::Text(owner.key().to_string())],
                )
                .await?;
            let Some(row) = rows.next().await? else {
                return Err(WebStoreError::NotFound(format!("schedule run {run_id}")));
            };
            let mut rec = row_to_schedule_run(&row)?;
            drop(rows);

            guard
                .execute(
                    "UPDATE schedule_runs
                     SET status = ?1, finished_at = ?2, detail = ?3
                     WHERE id = ?4 AND owner_key = ?5",
                    vec![
                        Value::Text(status.clone()),
                        finished_param,
                        opt_text_param(redacted_detail.as_deref()),
                        Value::Text(run_id.to_string()),
                        Value::Text(owner.key().to_string()),
                    ],
                )
                .await?;

            if status == "completed" {
                let _ = guard
                    .execute(
                        "UPDATE schedules SET last_run_at = ?1, updated_at = ?1
                         WHERE id = ?2 AND owner_key = ?3",
                        vec![
                            Value::Text(now_str),
                            Value::Text(rec.schedule_id.clone()),
                            Value::Text(owner.key().to_string()),
                        ],
                    )
                    .await;
            }

            rec.status = status;
            rec.finished_at = if is_terminal { Some(now) } else { None };
            rec.detail = redacted_detail;
            Ok(rec)
        }
        .await;

        match res {
            Ok(val) => {
                guard.execute("COMMIT", ()).await?;
                Ok(val)
            }
            Err(err) => {
                let _ = guard.execute("ROLLBACK", ()).await;
                Err(err)
            }
        }
    }

    /// Marks in-flight (`pending`/`running`) schedule runs as `unknown` after restart
    /// rather than blindly replaying uncertain dispatches.
    pub async fn recover_interrupted_schedule_runs(
        &self,
        owner: &OwnerScope,
    ) -> Result<u64, WebStoreError> {
        let now_str = Utc::now().to_rfc3339();
        let detail = "interrupted before completion; manual review required";
        let guard = self.conn.lock().await;
        let changed = guard
            .execute(
                "UPDATE schedule_runs
                 SET status = 'unknown', finished_at = ?1, detail = ?2
                 WHERE owner_key = ?3 AND status IN ('pending', 'running')",
                vec![
                    Value::Text(now_str),
                    Value::Text(detail.to_string()),
                    Value::Text(owner.key().to_string()),
                ],
            )
            .await?;
        Ok(changed)
    }

    pub async fn get_delegation_intent(
        &self,
        owner: &OwnerScope,
        intent_id: &str,
    ) -> Result<Option<DelegationIntentRecord>, WebStoreError> {
        let guard = self.conn.lock().await;
        Self::get_delegation_intent_locked(&guard, owner, intent_id).await
    }

    async fn get_delegation_intent_locked(
        guard: &Connection,
        owner: &OwnerScope,
        intent_id: &str,
    ) -> Result<Option<DelegationIntentRecord>, WebStoreError> {
        let mut rows = guard
            .query(
                "SELECT id, owner_key, request_id, parent_session_id, target_session_id,
                        project_id, status, attempt, summary, created_at, updated_at
                 FROM delegation_intents
                 WHERE id = ?1 AND owner_key = ?2",
                vec![Value::Text(intent_id.to_string()), Value::Text(owner.key().to_string())],
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(None);
        };
        Ok(Some(row_to_delegation_intent(&row)?))
    }

    pub async fn list_delegation_intents(
        &self,
        owner: &OwnerScope,
        parent_session_id: Option<&str>,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DelegationIntentRecord>, WebStoreError> {
        let limit = limit.clamp(1, 500) as i64;
        let guard = self.conn.lock().await;
        let mut rows =
            match (parent_session_id, status) {
                (Some(pid), Some(st)) => guard
                    .query(
                        "SELECT id, owner_key, request_id, parent_session_id, target_session_id,
                                project_id, status, attempt, summary, created_at, updated_at
                         FROM delegation_intents
                         WHERE owner_key = ?1 AND parent_session_id = ?2 AND status = ?3
                         ORDER BY updated_at DESC
                         LIMIT ?4",
                        vec![
                            Value::Text(owner.key().to_string()),
                            Value::Text(pid.to_string()),
                            Value::Text(st.to_string()),
                            Value::Integer(limit),
                        ],
                    )
                    .await?,
                (Some(pid), None) => guard
                    .query(
                        "SELECT id, owner_key, request_id, parent_session_id, target_session_id,
                                project_id, status, attempt, summary, created_at, updated_at
                         FROM delegation_intents
                         WHERE owner_key = ?1 AND parent_session_id = ?2
                         ORDER BY updated_at DESC
                         LIMIT ?3",
                        vec![
                            Value::Text(owner.key().to_string()),
                            Value::Text(pid.to_string()),
                            Value::Integer(limit),
                        ],
                    )
                    .await?,
                (None, Some(st)) => guard
                    .query(
                        "SELECT id, owner_key, request_id, parent_session_id, target_session_id,
                                project_id, status, attempt, summary, created_at, updated_at
                         FROM delegation_intents
                         WHERE owner_key = ?1 AND status = ?2
                         ORDER BY updated_at DESC
                         LIMIT ?3",
                        vec![
                            Value::Text(owner.key().to_string()),
                            Value::Text(st.to_string()),
                            Value::Integer(limit),
                        ],
                    )
                    .await?,
                (None, None) => guard
                    .query(
                        "SELECT id, owner_key, request_id, parent_session_id, target_session_id,
                                project_id, status, attempt, summary, created_at, updated_at
                         FROM delegation_intents
                         WHERE owner_key = ?1
                         ORDER BY updated_at DESC
                         LIMIT ?2",
                        vec![Value::Text(owner.key().to_string()), Value::Integer(limit)],
                    )
                    .await?,
            };
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(row_to_delegation_intent(&row)?);
        }
        Ok(out)
    }

    /// Transitions a delegation intent status. Cancellation only succeeds for `queued` work;
    /// terminal states (`completed`, `failed`, `cancelled`) cannot be overwritten.
    pub async fn update_delegation_intent_status(
        &self,
        owner: &OwnerScope,
        intent_id: &str,
        status: &str,
        target_session_id: Option<&str>,
        summary: Option<&str>,
    ) -> Result<DelegationIntentRecord, WebStoreError> {
        let next = status.trim().to_ascii_lowercase();
        if !matches!(
            next.as_str(),
            "queued" | "running" | "completed" | "failed" | "cancelled" | "unknown"
        ) {
            return Err(WebStoreError::InvalidInput(format!(
                "unsupported delegation status: {next}"
            )));
        }
        let redacted_summary = summary.map(redact_audit_text);
        let guard = self.conn.lock().await;
        guard.execute("BEGIN IMMEDIATE", ()).await?;
        let res = async {
            let mut rec = Self::get_delegation_intent_locked(&guard, owner, intent_id)
                .await?
                .ok_or_else(|| WebStoreError::NotFound(format!("delegation {intent_id}")))?;

            if matches!(rec.status.as_str(), "completed" | "failed" | "cancelled") {
                return Err(WebStoreError::InvalidInput(format!(
                    "delegation {intent_id} is already in terminal state '{}'",
                    rec.status
                )));
            }
            if next == "cancelled" && rec.status != "queued" {
                return Err(WebStoreError::InvalidInput(format!(
                    "only queued delegations can be cancelled directly (current state '{}')",
                    rec.status
                )));
            }

            let now = Utc::now();
            let now_str = now.to_rfc3339();
            let new_target =
                target_session_id.map(str::to_string).or(rec.target_session_id.clone());
            let new_summary = redacted_summary.or(rec.summary.clone());

            guard
                .execute(
                    "UPDATE delegation_intents
                     SET status = ?1, target_session_id = ?2, summary = ?3, updated_at = ?4
                     WHERE id = ?5 AND owner_key = ?6",
                    vec![
                        Value::Text(next.clone()),
                        opt_text_param(new_target.as_deref()),
                        opt_text_param(new_summary.as_deref()),
                        Value::Text(now_str),
                        Value::Text(intent_id.to_string()),
                        Value::Text(owner.key().to_string()),
                    ],
                )
                .await?;

            rec.status = next;
            rec.target_session_id = new_target;
            rec.summary = new_summary;
            rec.updated_at = now;
            Ok(rec)
        }
        .await;

        match res {
            Ok(val) => {
                guard.execute("COMMIT", ()).await?;
                Ok(val)
            }
            Err(err) => {
                let _ = guard.execute("ROLLBACK", ()).await;
                Err(err)
            }
        }
    }

    /// Creates a linked retry attempt for a failed, cancelled, or unknown delegation intent,
    /// deduplicated by `(owner, new_request_id)`.
    pub async fn retry_delegation_intent(
        &self,
        owner: &OwnerScope,
        intent_id: &str,
        new_request_id: &str,
    ) -> Result<(DelegationIntentRecord, bool), WebStoreError> {
        let req_id = new_request_id.trim();
        if req_id.is_empty() {
            return Err(WebStoreError::InvalidInput("requestId is required".to_string()));
        }
        let guard = self.conn.lock().await;
        guard.execute("BEGIN IMMEDIATE", ()).await?;
        let res = async {
            let prior = Self::get_delegation_intent_locked(&guard, owner, intent_id)
                .await?
                .ok_or_else(|| WebStoreError::NotFound(format!("delegation {intent_id}")))?;
            if matches!(prior.status.as_str(), "queued" | "running") {
                return Err(WebStoreError::InvalidInput(format!(
                    "cannot retry delegation in active state '{}'",
                    prior.status
                )));
            }

            let mut existing = guard
                .query(
                    "SELECT id, owner_key, request_id, parent_session_id, target_session_id,
                            project_id, status, attempt, summary, created_at, updated_at
                     FROM delegation_intents
                     WHERE owner_key = ?1 AND request_id = ?2",
                    vec![Value::Text(owner.key().to_string()), Value::Text(req_id.to_string())],
                )
                .await?;
            if let Some(row) = existing.next().await? {
                return Ok((row_to_delegation_intent(&row)?, false));
            }
            drop(existing);

            let id = format!("del-{}", Uuid::new_v4().simple());
            let attempt = prior.attempt + 1;
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            let summary = prior
                .summary
                .as_deref()
                .map(|s| redact_audit_text(&format!("retry of {}: {s}", prior.id)))
                .or_else(|| Some(format!("retry of {}", prior.id)));

            guard
                .execute(
                    "INSERT INTO delegation_intents (
                        id, owner_key, request_id, parent_session_id, target_session_id,
                        project_id, status, attempt, summary, created_at, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', ?7, ?8, ?9, ?9)",
                    vec![
                        Value::Text(id.clone()),
                        Value::Text(owner.key().to_string()),
                        Value::Text(req_id.to_string()),
                        Value::Text(prior.parent_session_id.clone()),
                        opt_text_param(prior.target_session_id.as_deref()),
                        opt_text_param(prior.project_id.as_deref()),
                        Value::Integer(attempt as i64),
                        opt_text_param(summary.as_deref()),
                        Value::Text(now_str),
                    ],
                )
                .await?;

            Ok((
                DelegationIntentRecord {
                    id,
                    owner_key: owner.key().to_string(),
                    request_id: req_id.to_string(),
                    parent_session_id: prior.parent_session_id,
                    target_session_id: prior.target_session_id,
                    project_id: prior.project_id,
                    status: "queued".to_string(),
                    attempt,
                    summary,
                    created_at: now,
                    updated_at: now,
                },
                true,
            ))
        }
        .await;

        match res {
            Ok(val) => {
                guard.execute("COMMIT", ()).await?;
                Ok(val)
            }
            Err(err) => {
                let _ = guard.execute("ROLLBACK", ()).await;
                Err(err)
            }
        }
    }

    // -----------------------------------------------------------------------
    // Activity & Usage Events (Batch 05 boundary)
    // -----------------------------------------------------------------------

    /// Appends a redacted activity event and prunes old rows beyond `DEFAULT_ACTIVITY_RETENTION`.
    /// Unknown usage/cost values stay `NULL`.
    // Flat scalar columns mirror the `activity` table 1:1; a params struct would only rename them.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_activity_event(
        &self,
        owner: &OwnerScope,
        kind: &str,
        subject_id: Option<&str>,
        summary: &str,
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
        cost_usd: Option<f64>,
    ) -> Result<ActivityEvent, WebStoreError> {
        let safe_summary = redact_audit_text(summary);
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let guard = self.conn.lock().await;
        guard.execute("BEGIN IMMEDIATE", ()).await?;
        let res = async {
            guard
                .execute(
                    "INSERT INTO activity_events (
                        owner_key, kind, subject_id, summary, input_tokens, output_tokens, cost_usd, created_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    vec![
                        Value::Text(owner.key().to_string()),
                        Value::Text(kind.to_string()),
                        opt_text_param(subject_id),
                        Value::Text(safe_summary.clone()),
                        opt_i64_param(input_tokens),
                        opt_i64_param(output_tokens),
                        opt_f64_param(cost_usd),
                        Value::Text(now_str),
                    ],
                )
                .await?;
            let id = guard.last_insert_rowid();

            let _ = guard
                .execute(
                    "DELETE FROM activity_events
                     WHERE owner_key = ?1
                       AND id NOT IN (
                           SELECT id FROM activity_events
                           WHERE owner_key = ?1
                           ORDER BY id DESC
                           LIMIT ?2
                       )",
                    vec![
                        Value::Text(owner.key().to_string()),
                        Value::Integer(DEFAULT_ACTIVITY_RETENTION),
                    ],
                )
                .await;

            Ok(ActivityEvent {
                id,
                owner_key: owner.key().to_string(),
                kind: kind.to_string(),
                subject_id: subject_id.map(str::to_string),
                summary: safe_summary,
                input_tokens,
                output_tokens,
                cost_usd,
                created_at: now,
            })
        }
        .await;

        match res {
            Ok(val) => {
                guard.execute("COMMIT", ()).await?;
                Ok(val)
            }
            Err(err) => {
                let _ = guard.execute("ROLLBACK", ()).await;
                Err(err)
            }
        }
    }

    /// Returns recent activity events for `owner` (bounded `limit`).
    pub async fn list_activity_events(
        &self,
        owner: &OwnerScope,
        limit: usize,
    ) -> Result<Vec<ActivityEvent>, WebStoreError> {
        let guard = self.conn.lock().await;
        let mut rows = guard
            .query(
                "SELECT id, owner_key, kind, subject_id, summary, input_tokens, output_tokens, cost_usd, created_at
                 FROM activity_events
                 WHERE owner_key = ?1
                 ORDER BY id DESC
                 LIMIT ?2",
                vec![
                    Value::Text(owner.key().to_string()),
                    Value::Integer(limit.clamp(1, 500) as i64),
                ],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(ActivityEvent {
                id: val_i64(row.get_value(0)?),
                owner_key: val_text(row.get_value(1)?),
                kind: val_text(row.get_value(2)?),
                subject_id: val_opt_text(row.get_value(3)?),
                summary: val_text(row.get_value(4)?),
                input_tokens: val_opt_i64(row.get_value(5)?),
                output_tokens: val_opt_i64(row.get_value(6)?),
                cost_usd: val_opt_f64(row.get_value(7)?),
                created_at: parse_ts(&val_text(row.get_value(8)?)),
            });
        }
        Ok(out)
    }

    /// Aggregates usage strictly for `owner`. SQL `NULL` sums remain `None`.
    pub async fn summarize_usage(&self, owner: &OwnerScope) -> Result<UsageSummary, WebStoreError> {
        let guard = self.conn.lock().await;
        let mut rows = guard
            .query(
                "SELECT COUNT(*), SUM(input_tokens), SUM(output_tokens), SUM(cost_usd)
                 FROM activity_events
                 WHERE owner_key = ?1",
                vec![Value::Text(owner.key().to_string())],
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(UsageSummary {
                owner_key: owner.key().to_string(),
                event_count: 0,
                input_tokens: None,
                output_tokens: None,
                cost_usd: None,
            });
        };
        Ok(UsageSummary {
            owner_key: owner.key().to_string(),
            event_count: val_i64(row.get_value(0)?),
            input_tokens: val_opt_i64(row.get_value(1)?),
            output_tokens: val_opt_i64(row.get_value(2)?),
            cost_usd: val_opt_f64(row.get_value(3)?),
        })
    }
}

fn row_to_session_meta(row: &turso::Row) -> Result<SessionMetaRecord, WebStoreError> {
    let tags_raw = val_text(row.get_value(7)?);
    let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
    Ok(SessionMetaRecord {
        owner_key: val_text(row.get_value(0)?),
        session_id: val_text(row.get_value(1)?),
        custom_title: val_opt_text(row.get_value(2)?),
        archived: val_i64(row.get_value(3)?) != 0,
        archived_at: val_opt_text(row.get_value(4)?).map(|s| parse_ts(&s)),
        model_override: val_opt_text(row.get_value(5)?),
        provider_override: val_opt_text(row.get_value(6)?),
        tags,
        revision: val_i64(row.get_value(8)?).max(0) as u64,
        updated_at: parse_ts(&val_text(row.get_value(9)?)),
    })
}

fn row_to_schedule(row: &turso::Row) -> Result<ScheduleRecord, WebStoreError> {
    Ok(ScheduleRecord {
        id: val_text(row.get_value(0)?),
        owner_key: val_text(row.get_value(1)?),
        name: val_text(row.get_value(2)?),
        target_mode: val_text(row.get_value(3)?),
        target_session_id: val_opt_text(row.get_value(4)?),
        project_id: val_opt_text(row.get_value(5)?),
        kind: val_text(row.get_value(6)?),
        expression: val_text(row.get_value(7)?),
        timezone: val_text(row.get_value(8)?),
        status: val_text(row.get_value(9)?),
        next_run_at: val_opt_text(row.get_value(10)?),
        last_run_at: val_opt_text(row.get_value(11)?),
        misfire_policy: val_text(row.get_value(12)?),
        revision: val_i64(row.get_value(13)?).max(0) as u64,
        created_at: parse_ts(&val_text(row.get_value(14)?)),
        updated_at: parse_ts(&val_text(row.get_value(15)?)),
    })
}

fn row_to_schedule_run(row: &turso::Row) -> Result<ScheduleRunRecord, WebStoreError> {
    Ok(ScheduleRunRecord {
        id: val_text(row.get_value(0)?),
        owner_key: val_text(row.get_value(1)?),
        schedule_id: val_text(row.get_value(2)?),
        occurrence_key: val_text(row.get_value(3)?),
        status: val_text(row.get_value(4)?),
        attempt: val_i64(row.get_value(5)?).max(0) as u64,
        started_at: parse_ts(&val_text(row.get_value(6)?)),
        finished_at: val_opt_text(row.get_value(7)?).map(|s| parse_ts(&s)),
        detail: val_opt_text(row.get_value(8)?),
    })
}

fn row_to_delegation_intent(row: &turso::Row) -> Result<DelegationIntentRecord, WebStoreError> {
    Ok(DelegationIntentRecord {
        id: val_text(row.get_value(0)?),
        owner_key: val_text(row.get_value(1)?),
        request_id: val_text(row.get_value(2)?),
        parent_session_id: val_text(row.get_value(3)?),
        target_session_id: val_opt_text(row.get_value(4)?),
        project_id: val_opt_text(row.get_value(5)?),
        status: val_text(row.get_value(6)?),
        attempt: val_i64(row.get_value(7)?).max(0) as u64,
        summary: val_opt_text(row.get_value(8)?),
        created_at: parse_ts(&val_text(row.get_value(9)?)),
        updated_at: parse_ts(&val_text(row.get_value(10)?)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn empty_home_creates_db_and_reopens_idempotently() {
        let dir = TempDir::new().unwrap();
        let store = WebStore::open_at_data_root(dir.path()).await.unwrap();
        assert!(dir.path().join(DEFAULT_WEB_DB_FILE).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        drop(store);
        let store2 = WebStore::open_at_data_root(dir.path()).await.unwrap();
        assert!(store2.path().exists());
    }

    #[tokio::test]
    async fn rejects_newer_schema_version_and_preserves_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(DEFAULT_WEB_DB_FILE);
        {
            let store = WebStore::open_path(&path).await.unwrap();
            let guard = store.conn.lock().await;
            guard
                .execute(
                    "INSERT INTO schema_migrations (version, applied_at, description) VALUES (99, '2026-12-19T00:00:00Z', 'future')",
                    (),
                )
                .await
                .unwrap();
        }
        let err = WebStore::open_path(&path).await.unwrap_err();
        assert!(matches!(
            err,
            WebStoreError::IncompatibleVersion { found: 99, supported: WEB_SCHEMA_VERSION }
        ));
        assert!(path.exists());
    }

    #[tokio::test]
    async fn enforces_owner_isolation_across_host_and_two_users() {
        let dir = TempDir::new().unwrap();
        let store = WebStore::open_at_data_root(dir.path()).await.unwrap();
        let host = OwnerScope::Host;
        let alice = OwnerScope::from_authenticated(Some("alice")).unwrap();
        let bob = OwnerScope::from_authenticated(Some("bob")).unwrap();

        assert!(OwnerScope::from_authenticated(Some(HOST_OWNER_KEY)).is_err());

        store
            .upsert_session_meta(
                &alice,
                "shared-id",
                UpsertSessionMetaInput {
                    custom_title: Some(Some("Alice Title".into())),
                    archived: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .upsert_session_meta(
                &bob,
                "shared-id",
                UpsertSessionMetaInput {
                    custom_title: Some(Some("Bob Title".into())),
                    archived: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert!(store.get_session_meta(&host, "shared-id").await.unwrap().is_none());
        assert_eq!(
            store
                .get_session_meta(&alice, "shared-id")
                .await
                .unwrap()
                .unwrap()
                .custom_title
                .as_deref(),
            Some("Alice Title")
        );
        assert_eq!(
            store
                .get_session_meta(&bob, "shared-id")
                .await
                .unwrap()
                .unwrap()
                .custom_title
                .as_deref(),
            Some("Bob Title")
        );

        store
            .record_activity_event(&alice, "turn", Some("s1"), "Alice run", Some(10), None, None)
            .await
            .unwrap();
        store
            .record_activity_event(&bob, "turn", Some("s2"), "Bob run", Some(200), None, None)
            .await
            .unwrap();
        let alice_usage = store.summarize_usage(&alice).await.unwrap();
        let bob_usage = store.summarize_usage(&bob).await.unwrap();
        assert_eq!(alice_usage.input_tokens, Some(10));
        assert_eq!(alice_usage.cost_usd, None);
        assert_eq!(bob_usage.input_tokens, Some(200));
    }

    #[tokio::test]
    async fn settings_persist_preserve_unknown_keys_and_detect_revision_conflicts() {
        let dir = TempDir::new().unwrap();
        let alice = OwnerScope::User("alice".into());
        let mut extra = BTreeMap::new();
        extra.insert("futureKey".into(), serde_json::json!({ "nested": true }));
        {
            let store = WebStore::open_at_data_root(dir.path()).await.unwrap();
            let saved = store
                .save_owner_settings(
                    &alice,
                    SaveOwnerSettingsInput {
                        expected_revision: Some(0),
                        default_thinking_effort: Some("high".into()),
                        extra: Some(extra.clone()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(saved.revision, 1);

            let err = store
                .save_owner_settings(
                    &alice,
                    SaveOwnerSettingsInput {
                        expected_revision: Some(0),
                        default_thinking_effort: Some("low".into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(
                err,
                WebStoreError::Conflict { expected_revision: 0, current_revision: 1 }
            ));
        }

        let store2 = WebStore::open_at_data_root(dir.path()).await.unwrap();
        let loaded = store2.get_owner_settings(&alice).await.unwrap();
        assert_eq!(loaded.revision, 1);
        assert_eq!(loaded.default_thinking_effort, "high");
        assert_eq!(loaded.extra, extra);
    }

    #[tokio::test]
    async fn deduplicates_schedule_runs_and_delegation_intents() {
        let dir = TempDir::new().unwrap();
        let store = WebStore::open_at_data_root(dir.path()).await.unwrap();
        let host = OwnerScope::Host;

        let sched = store
            .create_schedule(
                &host,
                CreateScheduleInput {
                    name: "Hourly".into(),
                    target_mode: "session".into(),
                    target_session_id: Some("s1".into()),
                    project_id: None,
                    kind: "interval".into(),
                    expression: "3600".into(),
                    timezone: "UTC".into(),
                    next_run_at: None,
                    misfire_policy: None,
                },
            )
            .await
            .unwrap();

        let (r1, ins1) =
            store.record_schedule_run_intent(&host, &sched.id, "2026-12-19T12:00Z").await.unwrap();
        let (r2, ins2) =
            store.record_schedule_run_intent(&host, &sched.id, "2026-12-19T12:00Z").await.unwrap();
        assert!(ins1);
        assert!(!ins2);
        assert_eq!(r1.id, r2.id);

        let (d1, di1) = store
            .record_delegation_intent(
                &host,
                "req-1",
                "s1",
                Some("s2"),
                None,
                Some("Bearer sk-secret12345678"),
            )
            .await
            .unwrap();
        let (d2, di2) = store
            .record_delegation_intent(&host, "req-1", "s1", Some("s2"), None, Some("ignored"))
            .await
            .unwrap();
        assert!(di1);
        assert!(!di2);
        assert_eq!(d1.id, d2.id);
        assert!(!d1.summary.as_deref().unwrap().contains("sk-secret12345678"));
    }

    #[tokio::test]
    async fn backup_and_restore_preserves_records() {
        let dir = TempDir::new().unwrap();
        let backup_path = dir.path().join("backups/web.sqlite3");
        let alice = OwnerScope::User("alice".into());
        {
            let store = WebStore::open_at_data_root(dir.path()).await.unwrap();
            store
                .save_owner_settings(
                    &alice,
                    SaveOwnerSettingsInput {
                        default_thinking_effort: Some("max".into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            store.backup_to(&backup_path).await.unwrap();
        }
        let restored = WebStore::open_path(&backup_path).await.unwrap();
        assert_eq!(
            restored.get_owner_settings(&alice).await.unwrap().default_thinking_effort,
            "max"
        );
    }

    #[tokio::test]
    async fn bulk_archive_returns_per_item_outcomes() {
        let dir = TempDir::new().unwrap();
        let store = WebStore::open_at_data_root(dir.path()).await.unwrap();
        let alice = OwnerScope::User("alice".into());
        let outcomes = store
            .bulk_set_session_archived(&alice, &["s1".into(), "".into(), "s2".into()], true)
            .await
            .unwrap();
        assert_eq!(outcomes.len(), 3);
        assert!(outcomes[0].ok);
        assert!(!outcomes[1].ok);
        assert!(outcomes[2].ok);
    }
    #[tokio::test]
    async fn schedule_lifecycle_conflict_and_restart_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WebStore::open_at_data_root(tmp.path()).await.unwrap();
        let alice = OwnerScope::from_authenticated(Some("alice")).unwrap();
        let bob = OwnerScope::from_authenticated(Some("bob")).unwrap();

        let sched = store
            .create_schedule(
                &alice,
                CreateScheduleInput {
                    name: "Nightly audit".to_string(),
                    target_mode: "existing_session".to_string(),
                    target_session_id: Some("sess-1".to_string()),
                    project_id: None,
                    kind: "interval".to_string(),
                    expression: "3600s".to_string(),
                    timezone: "UTC".to_string(),
                    next_run_at: Some("2026-12-20T00:00:00Z".to_string()),
                    misfire_policy: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(sched.revision, 1);

        // Bob cannot modify Alice's schedule.
        let bob_err = store
            .update_schedule(
                &bob,
                &sched.id,
                UpdateScheduleInput { status: Some("paused".to_string()), ..Default::default() },
            )
            .await
            .unwrap_err();
        assert!(matches!(bob_err, WebStoreError::NotFound(_)));

        // Pause -> conflict on stale revision -> resume -> cancel.
        let paused = store
            .update_schedule(
                &alice,
                &sched.id,
                UpdateScheduleInput {
                    expected_revision: Some(1),
                    status: Some("paused".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(paused.status, "paused");
        assert_eq!(paused.revision, 2);

        let conflict = store
            .update_schedule(
                &alice,
                &sched.id,
                UpdateScheduleInput {
                    expected_revision: Some(1),
                    status: Some("running".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(
            conflict,
            WebStoreError::Conflict { expected_revision: 1, current_revision: 2 }
        ));

        // Record an in-flight run and recover it as `unknown` after restart.
        let (run, inserted) = store
            .record_schedule_run_intent(&alice, &sched.id, "2026-12-20T00:00:00Z")
            .await
            .unwrap();
        assert!(inserted);
        assert_eq!(run.status, "pending");

        let recovered = store.recover_interrupted_schedule_runs(&alice).await.unwrap();
        assert_eq!(recovered, 1);

        let runs = store.list_schedule_runs(&alice, Some(&sched.id), 10).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "unknown");
        assert!(runs[0].finished_at.is_some());
    }

    #[tokio::test]
    async fn delegation_cancel_and_retry_enforces_lifecycle_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WebStore::open_at_data_root(tmp.path()).await.unwrap();
        let alice = OwnerScope::from_authenticated(Some("alice")).unwrap();

        let (del, inserted) = store
            .record_delegation_intent(
                &alice,
                "req-del-1",
                "sess-parent",
                Some("sess-child"),
                None,
                Some("run tests"),
            )
            .await
            .unwrap();
        assert!(inserted);
        assert_eq!(del.status, "queued");

        // Cannot retry while still queued.
        let active_err =
            store.retry_delegation_intent(&alice, &del.id, "req-del-2").await.unwrap_err();
        assert!(matches!(active_err, WebStoreError::InvalidInput(_)));

        // Cancel queued work -> succeeds.
        let cancelled = store
            .update_delegation_intent_status(
                &alice,
                &del.id,
                "cancelled",
                None,
                Some("user cancelled"),
            )
            .await
            .unwrap();
        assert_eq!(cancelled.status, "cancelled");

        // Retry creates linked attempt 2 with idempotency protection.
        let (retry1, inserted1) =
            store.retry_delegation_intent(&alice, &del.id, "req-del-2").await.unwrap();
        assert!(inserted1);
        assert_eq!(retry1.attempt, 2);
        assert_eq!(retry1.status, "queued");

        let (retry2, inserted2) =
            store.retry_delegation_intent(&alice, &del.id, "req-del-2").await.unwrap();
        assert!(!inserted2);
        assert_eq!(retry2.id, retry1.id);

        let all =
            store.list_delegation_intents(&alice, Some("sess-parent"), None, 10).await.unwrap();
        assert_eq!(all.len(), 2);
    }

    #[tokio::test]
    async fn create_schedule_computes_next_run_at_for_interval_and_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = WebStore::open_path(dir.path().join("web.sqlite3")).await.unwrap();
        let owner = OwnerScope::from_authenticated(Some("alice")).unwrap();

        let interval_sched = store
            .create_schedule(
                &owner,
                CreateScheduleInput {
                    name: "heartbeat".to_string(),
                    target_mode: "existing_session".to_string(),
                    target_session_id: Some("sess-1".to_string()),
                    project_id: None,
                    kind: "interval".to_string(),
                    expression: "300s".to_string(),
                    timezone: "UTC".to_string(),
                    next_run_at: None,
                    misfire_policy: Some("fire_once".to_string()),
                },
            )
            .await
            .unwrap();
        let next_dt = DateTime::parse_from_rfc3339(interval_sched.next_run_at.as_deref().unwrap())
            .unwrap()
            .with_timezone(&Utc);
        let diff = next_dt.signed_duration_since(interval_sched.created_at).num_seconds();
        assert!((295..=305).contains(&diff), "expected ~300s diff, got {diff}");

        let target_ts = "2030-01-01T12:00:00Z";
        let once_sched = store
            .create_schedule(
                &owner,
                CreateScheduleInput {
                    name: "one-off".to_string(),
                    target_mode: "existing_session".to_string(),
                    target_session_id: Some("sess-1".to_string()),
                    project_id: None,
                    kind: "once".to_string(),
                    expression: target_ts.to_string(),
                    timezone: "UTC".to_string(),
                    next_run_at: None,
                    misfire_policy: None,
                },
            )
            .await
            .unwrap();
        assert!(once_sched.next_run_at.as_deref().unwrap().starts_with("2030-01-01T12:00:00"));
    }

    #[tokio::test]
    async fn create_schedule_validates_kind_target_misfire_and_interval() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WebStore::open_at_data_root(tmp.path()).await.unwrap();
        let alice = OwnerScope::from_authenticated(Some("alice")).unwrap();

        let bad_kind = store
            .create_schedule(
                &alice,
                CreateScheduleInput {
                    name: "bad kind".to_string(),
                    target_mode: "existing_session".to_string(),
                    target_session_id: Some("sess-1".to_string()),
                    project_id: None,
                    kind: "hourly".to_string(),
                    expression: "3600".to_string(),
                    timezone: "UTC".to_string(),
                    next_run_at: None,
                    misfire_policy: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(bad_kind, WebStoreError::InvalidInput(_)));

        let bad_interval = store
            .create_schedule(
                &alice,
                CreateScheduleInput {
                    name: "too fast".to_string(),
                    target_mode: "existing_session".to_string(),
                    target_session_id: Some("sess-1".to_string()),
                    project_id: None,
                    kind: "interval".to_string(),
                    expression: "5s".to_string(),
                    timezone: "UTC".to_string(),
                    next_run_at: None,
                    misfire_policy: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(bad_interval, WebStoreError::InvalidInput(_)));

        let bad_cron = store
            .create_schedule(
                &alice,
                CreateScheduleInput {
                    name: "bad cron".to_string(),
                    target_mode: "project_new_session".to_string(),
                    target_session_id: None,
                    project_id: Some("proj-1".to_string()),
                    kind: "cron".to_string(),
                    expression: "* *".to_string(),
                    timezone: "UTC".to_string(),
                    next_run_at: None,
                    misfire_policy: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(bad_cron, WebStoreError::InvalidInput(_)));
    }
}
