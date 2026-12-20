//! First-class, session-independent project registry with access control,
//! schema migration, and corruption-safe atomic persistence.
//!
//! Projects are stored under `<base_dir>/projects/registry.json` as a
//! schema-versioned JSON envelope, independent of any session directory.
//! All mutations serialize across threads (`Mutex`) and processes
//! (`std::fs::File::lock`), then rewrite the file atomically via
//! [`crate::persistence::atomic_write`] followed by a parent-directory sync on
//! Unix. Damaged files fail closed and are never silently reset.

use std::fs::{self, File, OpenOptions};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::persistence::atomic_write;

/// Current on-disk schema version for `projects/registry.json`.
///
/// - Version 1: initial registry envelope (no `revision` field on projects).
/// - Version 2: adds monotonic `revision` for optimistic concurrency.
pub const PROJECT_SCHEMA_VERSION: u32 = 2;

const MAX_NAME_LEN: usize = 120;
const MAX_DESCRIPTION_LEN: usize = 2000;
const MAX_INSTRUCTIONS_LEN: usize = 8000;
const MAX_REF_LEN: usize = 120;
const MAX_REF_LIST_LEN: usize = 64;
const REGISTRY_DIR: &str = "projects";
const REGISTRY_FILE: &str = "registry.json";
const LOCK_FILE: &str = ".registry.lock";

/// A persistent, owner-scoped project record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: String,
    /// `None` for the local unauthenticated host scope; `Some(username)` for
    /// authenticated multi-user accounts (matching ACP `ConnectionMeta::owner`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Canonical absolute filesystem path to the project directory.
    pub canonical_dir: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<DateTime<Utc>>,
    /// Monotonic revision counter for optimistic concurrency checks.
    #[serde(default = "default_revision")]
    pub revision: u64,
    /// Optional project-level default configuration (non-secret overrides).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<ProjectConfig>,
}

/// Optional, non-secret project-level configuration overrides.
///
/// Inheritance order for new sessions is strictly:
/// explicit session selection > project defaults > global defaults.
/// Secrets and API keys must remain in existing credential stores and are
/// rejected if supplied here.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}

impl ProjectConfig {
    /// Returns `true` when no override fields are set.
    pub fn is_empty(&self) -> bool {
        self.instructions.is_none()
            && self.skills.is_none()
            && self.mcp_servers.is_none()
            && self.default_provider.is_none()
            && self.default_model.is_none()
    }
}

/// Resolves effective configuration for a new session using strict precedence:
/// `explicit` > `project` > `global`.
pub fn resolve_project_config(
    explicit: &ProjectConfig,
    project: Option<&ProjectConfig>,
    global: &ProjectConfig,
) -> ProjectConfig {
    let pick_str = |e: &Option<String>, p: Option<&Option<String>>, g: &Option<String>| {
        e.clone().or_else(|| p.and_then(|v| v.clone())).or_else(|| g.clone())
    };
    let pick_vec =
        |e: &Option<Vec<String>>, p: Option<&Option<Vec<String>>>, g: &Option<Vec<String>>| {
            e.clone().or_else(|| p.and_then(|v| v.clone())).or_else(|| g.clone())
        };
    ProjectConfig {
        instructions: pick_str(
            &explicit.instructions,
            project.map(|c| &c.instructions),
            &global.instructions,
        ),
        skills: pick_vec(&explicit.skills, project.map(|c| &c.skills), &global.skills),
        mcp_servers: pick_vec(
            &explicit.mcp_servers,
            project.map(|c| &c.mcp_servers),
            &global.mcp_servers,
        ),
        default_provider: pick_str(
            &explicit.default_provider,
            project.map(|c| &c.default_provider),
            &global.default_provider,
        ),
        default_model: pick_str(
            &explicit.default_model,
            project.map(|c| &c.default_model),
            &global.default_model,
        ),
    }
}

fn looks_like_secret(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.starts_with("sk-")
        || lower.starts_with("bearer ")
        || lower.contains("api_key=")
        || lower.contains("apikey=")
        || lower.contains("password=")
        || lower.contains("secret=")
        || lower.contains("access_token=")
}

fn validate_ref_name(raw: &str, kind: &str) -> Result<String, ProjectError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProjectError::InvalidInput(format!("{kind} name cannot be empty")));
    }
    if trimmed.len() > MAX_REF_LEN {
        return Err(ProjectError::InvalidInput(format!(
            "{kind} name exceeds {MAX_REF_LEN} characters"
        )));
    }
    if trimmed.chars().any(char::is_control)
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return Err(ProjectError::InvalidInput(format!("invalid {kind} reference: {trimmed}")));
    }
    if looks_like_secret(trimmed) {
        return Err(ProjectError::InvalidInput(format!(
            "{kind} reference must not contain credentials or secrets"
        )));
    }
    Ok(trimmed.to_string())
}

/// Validates and normalizes a [`ProjectConfig`], rejecting oversized strings,
/// control characters, path traversal in references, and inline secrets.
pub fn validate_project_config(cfg: &ProjectConfig) -> Result<ProjectConfig, ProjectError> {
    let instructions = match cfg.instructions.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                if trimmed.len() > MAX_INSTRUCTIONS_LEN {
                    return Err(ProjectError::InvalidInput(format!(
                        "project instructions exceed {MAX_INSTRUCTIONS_LEN} characters"
                    )));
                }
                if trimmed.contains('\0') {
                    return Err(ProjectError::InvalidInput(
                        "project instructions must not contain NUL bytes".to_string(),
                    ));
                }
                Some(trimmed.to_string())
            }
        }
        None => None,
    };

    let validate_list =
        |maybe: &Option<Vec<String>>, kind: &str| -> Result<Option<Vec<String>>, ProjectError> {
            let Some(items) = maybe else {
                return Ok(None);
            };
            if items.len() > MAX_REF_LIST_LEN {
                return Err(ProjectError::InvalidInput(format!(
                    "too many {kind} references (max {MAX_REF_LIST_LEN})"
                )));
            }
            let mut out = Vec::with_capacity(items.len());
            for raw in items {
                let norm = validate_ref_name(raw, kind)?;
                if !out.contains(&norm) {
                    out.push(norm);
                }
            }
            Ok(Some(out))
        };

    let skills = validate_list(&cfg.skills, "skill")?;
    let mcp_servers = validate_list(&cfg.mcp_servers, "MCP server")?;

    let validate_opt_id =
        |maybe: &Option<String>, field: &str| -> Result<Option<String>, ProjectError> {
            let Some(raw) = maybe else {
                return Ok(None);
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.len() > MAX_REF_LEN || trimmed.chars().any(char::is_control) {
                return Err(ProjectError::InvalidInput(format!("invalid {field} value")));
            }
            if looks_like_secret(trimmed) {
                return Err(ProjectError::InvalidInput(format!(
                    "{field} must reference a configured name, not a secret"
                )));
            }
            Ok(Some(trimmed.to_string()))
        };

    Ok(ProjectConfig {
        instructions,
        skills,
        mcp_servers,
        default_provider: validate_opt_id(&cfg.default_provider, "defaultProvider")?,
        default_model: validate_opt_id(&cfg.default_model, "defaultModel")?,
    })
}

fn default_revision() -> u64 {
    1
}

/// Parameters for creating a new project record.
#[derive(Debug, Clone, Default)]
pub struct CreateProjectInput {
    pub canonical_dir: String,
    pub name: Option<String>,
    pub description: Option<String>,
}

/// Partial update parameters for an existing project record.
#[derive(Debug, Clone, Default)]
pub struct UpdateProjectInput {
    pub name: Option<String>,
    pub description: Option<String>,
    pub archived: Option<bool>,
    /// Optional optimistic-concurrency guard; fails with [`ProjectError::Conflict`]
    /// if the stored project's revision differs.
    pub expected_revision: Option<u64>,
    /// Optional replacement for project-level default configuration.
    pub config: Option<ProjectConfig>,
}

/// Errors produced by [`ProjectStore`].
#[derive(Debug, Error)]
pub enum ProjectError {
    #[error("project not found: {0}")]
    NotFound(String),

    #[error("a project already exists for directory {0}")]
    DuplicateDirectory(String),

    #[error("invalid project input: {0}")]
    InvalidInput(String),

    #[error(
        "project {id} was modified concurrently (expected revision {expected}, actual {actual})"
    )]
    Conflict { id: String, expected: u64, actual: u64 },

    #[error("unsupported project registry schema version: {0}")]
    UnsupportedSchema(u32),

    #[error("project registry at {path} is corrupt and will not be overwritten: {reason}")]
    CorruptRegistry { path: String, reason: String },

    #[error("project registry I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("project registry JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegistryEnvelope {
    schema_version: u32,
    #[serde(default)]
    projects: Vec<Project>,
}

impl Default for RegistryEnvelope {
    fn default() -> Self {
        Self { schema_version: PROJECT_SCHEMA_VERSION, projects: Vec::new() }
    }
}

/// Durable, concurrency-safe store for [`Project`] records.
pub struct ProjectStore {
    dir: PathBuf,
    registry_path: PathBuf,
    lock_path: PathBuf,
    /// Serializes operations within the same process; paired with an OS file
    /// lock so separate server processes sharing `base_dir` stay consistent.
    guard: Mutex<()>,
}

impl std::fmt::Debug for ProjectStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectStore").field("registry_path", &self.registry_path).finish()
    }
}

impl ProjectStore {
    /// Creates a store rooted at `<base_dir>/projects/registry.json`.
    pub fn new(base_dir: impl AsRef<Path>) -> Self {
        let dir = base_dir.as_ref().join(REGISTRY_DIR);
        Self {
            registry_path: dir.join(REGISTRY_FILE),
            lock_path: dir.join(LOCK_FILE),
            dir,
            guard: Mutex::new(()),
        }
    }

    pub fn registry_path(&self) -> &Path {
        &self.registry_path
    }

    /// Creates a new project record atomically. Enforces path safety (no
    /// relative paths, no `..` traversal, no NUL bytes), canonicalizes the
    /// directory, and enforces uniqueness within `owner` scope.
    pub fn create(
        &self,
        owner: Option<&str>,
        input: CreateProjectInput,
    ) -> Result<Project, ProjectError> {
        let canonical_path = validate_project_directory(&input.canonical_dir)?;
        let canonical_dir = canonical_path.to_string_lossy().into_owned();

        let default_name = canonical_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| canonical_dir.clone());
        let name = match input.name.as_deref() {
            Some(n) if !n.trim().is_empty() => validate_name(n)?,
            Some(_) => {
                return Err(ProjectError::InvalidInput("project name cannot be empty".to_string()));
            }
            None => validate_name(&default_name)?,
        };
        let description = validate_description(input.description.as_deref().unwrap_or(""))?;

        let _mem = self.guard.lock().unwrap_or_else(|p| p.into_inner());
        let _file_lock = self.lock_exclusive()?;
        let mut envelope = self.read_unlocked()?;

        if envelope
            .projects
            .iter()
            .any(|p| p.owner.as_deref() == owner && p.canonical_dir == canonical_dir)
        {
            return Err(ProjectError::DuplicateDirectory(canonical_dir));
        }

        let now = Utc::now();
        let project = Project {
            id: Uuid::new_v4().to_string(),
            owner: owner.map(str::to_string),
            canonical_dir,
            name,
            description,
            created_at: now,
            updated_at: now,
            archived: false,
            archived_at: None,
            revision: 1,
            config: None,
        };
        envelope.projects.push(project.clone());
        envelope.schema_version = PROJECT_SCHEMA_VERSION;
        self.write_unlocked(&envelope)?;
        Ok(project)
    }

    /// Finds a project owned by `owner` matching `canonical_dir` (including
    /// archived records). Returns `Ok(None)` if absent or owned by someone else.
    pub fn find_by_canonical_dir(
        &self,
        owner: Option<&str>,
        canonical_dir: &str,
    ) -> Result<Option<Project>, ProjectError> {
        let _mem = self.guard.lock().unwrap_or_else(|p| p.into_inner());
        let _file_lock = self.lock_shared()?;
        let envelope = self.read_unlocked()?;
        Ok(envelope
            .projects
            .into_iter()
            .find(|p| p.owner.as_deref() == owner && p.canonical_dir == canonical_dir))
    }

    /// Reads a single project belonging to `owner`. Returns
    /// [`ProjectError::NotFound`] both for unknown IDs and for records owned
    /// by another user so callers cannot probe foreign IDs.
    pub fn get(&self, owner: Option<&str>, id: &str) -> Result<Project, ProjectError> {
        let id = id.trim();
        if id.is_empty() {
            return Err(ProjectError::InvalidInput("project id is required".to_string()));
        }
        let _mem = self.guard.lock().unwrap_or_else(|p| p.into_inner());
        let _file_lock = self.lock_shared()?;
        let envelope = self.read_unlocked()?;
        envelope
            .projects
            .into_iter()
            .find(|p| p.id == id && p.owner.as_deref() == owner)
            .ok_or_else(|| ProjectError::NotFound(id.to_string()))
    }

    /// Revalidates an owned project's directory at use time, rejecting deleted
    /// directories or symlink replacements that resolve to a different target.
    pub fn revalidate_dir(&self, owner: Option<&str>, id: &str) -> Result<PathBuf, ProjectError> {
        let project = self.get(owner, id)?;
        let actual = fs::canonicalize(&project.canonical_dir).map_err(|e| {
            ProjectError::InvalidInput(format!(
                "project directory is unavailable: {} ({e})",
                project.canonical_dir
            ))
        })?;
        if actual.to_string_lossy() != project.canonical_dir {
            return Err(ProjectError::InvalidInput(format!(
                "project directory changed target since registration: {}",
                project.canonical_dir
            )));
        }
        if !fs::metadata(&actual).is_ok_and(|m| m.is_dir()) {
            return Err(ProjectError::InvalidInput(format!(
                "project path is no longer a directory: {}",
                project.canonical_dir
            )));
        }
        Ok(actual)
    }

    /// Lists projects belonging to `owner`, sorted newest-updated first then
    /// by display name.
    pub fn list(
        &self,
        owner: Option<&str>,
        include_archived: bool,
    ) -> Result<Vec<Project>, ProjectError> {
        let _mem = self.guard.lock().unwrap_or_else(|p| p.into_inner());
        let _file_lock = self.lock_shared()?;
        let envelope = self.read_unlocked()?;
        let mut items: Vec<Project> = envelope
            .projects
            .into_iter()
            .filter(|p| p.owner.as_deref() == owner && (include_archived || !p.archived))
            .collect();
        items.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(items)
    }

    /// Atomically updates mutable fields of a project owned by `owner`.
    pub fn update(
        &self,
        owner: Option<&str>,
        id: &str,
        patch: UpdateProjectInput,
    ) -> Result<Project, ProjectError> {
        let id = id.trim();
        if id.is_empty() {
            return Err(ProjectError::InvalidInput("project id is required".to_string()));
        }
        let name = patch.name.as_deref().map(validate_name).transpose()?;
        let description = patch.description.as_deref().map(validate_description).transpose()?;
        let config = patch.config.as_ref().map(validate_project_config).transpose()?;

        let _mem = self.guard.lock().unwrap_or_else(|p| p.into_inner());
        let _file_lock = self.lock_exclusive()?;
        let mut envelope = self.read_unlocked()?;
        let Some(project) =
            envelope.projects.iter_mut().find(|p| p.id == id && p.owner.as_deref() == owner)
        else {
            return Err(ProjectError::NotFound(id.to_string()));
        };

        if let Some(expected) = patch.expected_revision
            && project.revision != expected
        {
            return Err(ProjectError::Conflict {
                id: project.id.clone(),
                expected,
                actual: project.revision,
            });
        }

        let mut changed = false;
        if let Some(new_name) = name
            && project.name != new_name
        {
            project.name = new_name;
            changed = true;
        }
        if let Some(new_desc) = description
            && project.description != new_desc
        {
            project.description = new_desc;
            changed = true;
        }
        if let Some(archived) = patch.archived
            && project.archived != archived
        {
            project.archived = archived;
            project.archived_at = if archived { Some(Utc::now()) } else { None };
            changed = true;
        }

        if let Some(new_cfg) = config {
            let normalized = if new_cfg.is_empty() { None } else { Some(new_cfg) };
            if project.config != normalized {
                project.config = normalized;
                changed = true;
            }
        }

        if changed {
            project.revision = project.revision.saturating_add(1);
            project.updated_at = Utc::now();
            let updated = project.clone();
            envelope.schema_version = PROJECT_SCHEMA_VERSION;
            self.write_unlocked(&envelope)?;
            Ok(updated)
        } else {
            Ok(project.clone())
        }
    }

    /// Repeatable, idempotent schema migration. Upgrades older supported
    /// envelopes (e.g. v1 -> v2) atomically on disk and returns `Ok(true)` if
    /// the file was rewritten, `Ok(false)` if already current or absent.
    pub fn migrate(&self) -> Result<bool, ProjectError> {
        let _mem = self.guard.lock().unwrap_or_else(|p| p.into_inner());
        if !self.registry_path.exists() {
            return Ok(false);
        }
        let _file_lock = self.lock_exclusive()?;
        let (envelope, migrated) = self.read_with_migration_flag()?;
        if !migrated {
            return Ok(false);
        }
        self.write_unlocked(&envelope)?;
        Ok(true)
    }

    /// Creates a private backup copy of the current `registry.json` alongside
    /// the registry file. Returns `Ok(None)` if no registry file exists yet.
    pub fn create_backup(&self) -> Result<Option<PathBuf>, ProjectError> {
        let _mem = self.guard.lock().unwrap_or_else(|p| p.into_inner());
        if !self.registry_path.exists() {
            return Ok(None);
        }
        let _file_lock = self.lock_shared()?;
        let bytes = fs::read(&self.registry_path)?;
        let stamp = Utc::now().format("%Y%m%dT%H%M%S%fZ");
        let backup = self.dir.join(format!("registry.json.bak-{stamp}"));
        atomic_write(&backup, &bytes)?;
        set_file_mode_private(&backup);
        sync_dir(&self.dir);
        Ok(Some(backup))
    }

    fn ensure_dir(&self) -> Result<(), ProjectError> {
        if !self.dir.exists() {
            fs::create_dir_all(&self.dir)?;
            set_dir_mode_private(&self.dir);
        }
        Ok(())
    }

    fn open_lock_file(&self) -> Result<File, ProjectError> {
        self.ensure_dir()?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock_path)?;
        set_file_mode_private(&self.lock_path);
        Ok(file)
    }

    fn lock_exclusive(&self) -> Result<File, ProjectError> {
        let file = self.open_lock_file()?;
        file.lock()?;
        Ok(file)
    }

    fn lock_shared(&self) -> Result<Option<File>, ProjectError> {
        if !self.registry_path.exists() {
            return Ok(None);
        }
        let file = self.open_lock_file()?;
        file.lock_shared()?;
        Ok(Some(file))
    }

    fn read_unlocked(&self) -> Result<RegistryEnvelope, ProjectError> {
        let (envelope, _) = self.read_with_migration_flag()?;
        Ok(envelope)
    }

    fn read_with_migration_flag(&self) -> Result<(RegistryEnvelope, bool), ProjectError> {
        if !self.registry_path.exists() {
            return Ok((RegistryEnvelope::default(), false));
        }
        let bytes = fs::read(&self.registry_path)?;
        let mut envelope: RegistryEnvelope =
            serde_json::from_slice(&bytes).map_err(|e| ProjectError::CorruptRegistry {
                path: self.registry_path.to_string_lossy().into_owned(),
                reason: e.to_string(),
            })?;
        match envelope.schema_version {
            PROJECT_SCHEMA_VERSION => Ok((envelope, false)),
            1 => {
                for p in &mut envelope.projects {
                    if p.revision == 0 {
                        p.revision = 1;
                    }
                }
                envelope.schema_version = PROJECT_SCHEMA_VERSION;
                Ok((envelope, true))
            }
            other => Err(ProjectError::UnsupportedSchema(other)),
        }
    }

    fn write_unlocked(&self, envelope: &RegistryEnvelope) -> Result<(), ProjectError> {
        self.ensure_dir()?;
        let json = serde_json::to_vec_pretty(envelope)?;
        atomic_write(&self.registry_path, &json)?;
        set_file_mode_private(&self.registry_path);
        sync_dir(&self.dir);
        Ok(())
    }
}

/// Validates and canonicalizes a candidate project directory path.
///
/// Rejects empty strings, NUL bytes, relative paths, and `..` traversal
/// components before canonicalization so callers cannot sneak out of a prefix.
pub fn validate_project_directory(raw_dir: &str) -> Result<PathBuf, ProjectError> {
    let trimmed = raw_dir.trim();
    if trimmed.is_empty() {
        return Err(ProjectError::InvalidInput("directory is required".to_string()));
    }
    if trimmed.contains('\0') {
        return Err(ProjectError::InvalidInput("directory contains invalid NUL byte".to_string()));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(ProjectError::InvalidInput("directory must be an absolute path".to_string()));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(ProjectError::InvalidInput(
            "directory must not contain '..' path traversal".to_string(),
        ));
    }
    let canonical = fs::canonicalize(path).map_err(|e| {
        ProjectError::InvalidInput(format!("directory is unavailable: {trimmed} ({e})"))
    })?;
    let meta = fs::metadata(&canonical).map_err(|e| {
        ProjectError::InvalidInput(format!("cannot stat directory: {trimmed} ({e})"))
    })?;
    if !meta.is_dir() {
        return Err(ProjectError::InvalidInput("path must be a directory".to_string()));
    }
    Ok(canonical)
}

fn validate_name(raw: &str) -> Result<String, ProjectError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProjectError::InvalidInput("project name cannot be empty".to_string()));
    }
    if trimmed.chars().count() > MAX_NAME_LEN {
        return Err(ProjectError::InvalidInput(format!(
            "project name must be at most {MAX_NAME_LEN} characters"
        )));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(ProjectError::InvalidInput(
            "project name cannot contain control characters".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_description(raw: &str) -> Result<String, ProjectError> {
    let trimmed = raw.trim();
    if trimmed.chars().count() > MAX_DESCRIPTION_LEN {
        return Err(ProjectError::InvalidInput(format!(
            "project description must be at most {MAX_DESCRIPTION_LEN} characters"
        )));
    }
    Ok(trimmed.to_string())
}

#[cfg(unix)]
fn sync_dir(dir: &Path) {
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) {}

#[cfg(unix)]
fn set_dir_mode_private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn set_dir_mode_private(_path: &Path) {}

#[cfg(unix)]
fn set_file_mode_private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_file_mode_private(_path: &Path) {}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;

    #[test]
    fn zero_session_project_survives_store_reopen() {
        let base = tempfile::tempdir().unwrap();
        let proj_dir = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(proj_dir.path()).unwrap().to_string_lossy().into_owned();

        let created = ProjectStore::new(base.path())
            .create(
                Some("alice"),
                CreateProjectInput {
                    canonical_dir: proj_dir.path().to_string_lossy().into_owned(),
                    name: Some("Alpha".to_string()),
                    description: Some("First project".to_string()),
                },
            )
            .unwrap();
        assert_eq!(created.revision, 1);
        assert_eq!(created.owner.as_deref(), Some("alice"));
        assert_eq!(created.canonical_dir, canonical);

        let reopened = ProjectStore::new(base.path());
        assert_eq!(reopened.get(Some("alice"), &created.id).unwrap(), created);
        assert!(!base.path().join("projects/registry.json.tmp").exists());
    }

    #[test]
    fn concurrent_duplicate_create_produces_one_record() {
        let base = tempfile::tempdir().unwrap();
        let proj_dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ProjectStore::new(base.path()));
        let dir_str = proj_dir.path().to_string_lossy().into_owned();

        let handles: Vec<_> = (0..12)
            .map(|i| {
                let s = store.clone();
                let d = dir_str.clone();
                thread::spawn(move || {
                    s.create(
                        Some("alice"),
                        CreateProjectInput {
                            canonical_dir: d,
                            name: Some(format!("Attempt {i}")),
                            description: None,
                        },
                    )
                })
            })
            .collect();

        let mut ok = 0usize;
        let mut dup = 0usize;
        for h in handles {
            match h.join().unwrap() {
                Ok(_) => ok += 1,
                Err(ProjectError::DuplicateDirectory(_)) => dup += 1,
                Err(other) => panic!("unexpected error: {other}"),
            }
        }
        assert_eq!(ok, 1);
        assert_eq!(dup, 11);
        assert_eq!(store.list(Some("alice"), true).unwrap().len(), 1);
    }

    #[test]
    fn traversal_and_relative_paths_are_rejected() {
        let base = tempfile::tempdir().unwrap();
        let store = ProjectStore::new(base.path());

        for bad in ["relative/path", "./local", "/tmp/../etc", ""] {
            let err = store
                .create(
                    Some("alice"),
                    CreateProjectInput { canonical_dir: bad.to_string(), ..Default::default() },
                )
                .unwrap_err();
            assert!(
                matches!(err, ProjectError::InvalidInput(_)),
                "expected InvalidInput for {bad:?}, got {err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_replacement_is_detected_on_revalidation() {
        let base = tempfile::tempdir().unwrap();
        let real_a = tempfile::tempdir().unwrap();
        let real_b = tempfile::tempdir().unwrap();
        let store = ProjectStore::new(base.path());

        let created = store
            .create(
                Some("alice"),
                CreateProjectInput {
                    canonical_dir: real_a.path().to_string_lossy().into_owned(),
                    name: Some("Reval".to_string()),
                    description: None,
                },
            )
            .unwrap();
        assert!(store.revalidate_dir(Some("alice"), &created.id).is_ok());

        // Replace directory with symlink to another path.
        let path_a = PathBuf::from(&created.canonical_dir);
        let backup = base.path().join("moved-a");
        fs::rename(&path_a, &backup).unwrap();
        std::os::unix::fs::symlink(real_b.path(), &path_a).unwrap();

        let err = store.revalidate_dir(Some("alice"), &created.id).unwrap_err();
        assert!(matches!(err, ProjectError::InvalidInput(_)));
        // Clean up so tempdirs drop cleanly.
        let _ = fs::remove_file(&path_a);
        let _ = fs::rename(&backup, &path_a);
    }

    #[test]
    fn corrupt_registry_fails_closed_without_overwriting() {
        let base = tempfile::tempdir().unwrap();
        let proj_dir = tempfile::tempdir().unwrap();
        let dir = base.path().join("projects");
        fs::create_dir_all(&dir).unwrap();
        let damaged = b"{not valid json";
        let reg = dir.join("registry.json");
        fs::write(&reg, damaged).unwrap();

        let store = ProjectStore::new(base.path());
        assert!(matches!(store.list(None, true), Err(ProjectError::CorruptRegistry { .. })));
        assert!(matches!(
            store.create(
                None,
                CreateProjectInput {
                    canonical_dir: proj_dir.path().to_string_lossy().into_owned(),
                    ..Default::default()
                }
            ),
            Err(ProjectError::CorruptRegistry { .. })
        ));
        // Damaged bytes must remain untouched.
        assert_eq!(fs::read(&reg).unwrap(), damaged);
    }

    #[test]
    fn v1_to_v2_migration_is_repeatable_and_backup_works() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("projects");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("registry.json"),
            r#"{"schemaVersion":1,"projects":[{"id":"p1","owner":"alice","canonicalDir":"/tmp/a","name":"Legacy","description":"","createdAt":"2026-12-19T00:00:00Z","updatedAt":"2026-12-19T00:00:00Z","archived":false}]}"#,
        )
        .unwrap();

        let store = ProjectStore::new(base.path());
        assert!(store.migrate().unwrap());
        assert!(!store.migrate().unwrap()); // idempotent second run

        let p = store.get(Some("alice"), "p1").unwrap();
        assert_eq!(p.revision, 1);

        let backup = store.create_backup().unwrap().expect("backup file");
        assert!(backup.exists());
        let env: RegistryEnvelope = serde_json::from_slice(&fs::read(&backup).unwrap()).unwrap();
        assert_eq!(env.schema_version, PROJECT_SCHEMA_VERSION);
    }

    #[test]
    fn stale_revision_and_unsupported_schema_fail_safely() {
        let base = tempfile::tempdir().unwrap();
        let proj_dir = tempfile::tempdir().unwrap();
        let store = ProjectStore::new(base.path());

        let created = store
            .create(
                Some("alice"),
                CreateProjectInput {
                    canonical_dir: proj_dir.path().to_string_lossy().into_owned(),
                    name: Some("Alpha".to_string()),
                    description: None,
                },
            )
            .unwrap();
        let updated = store
            .update(
                Some("alice"),
                &created.id,
                UpdateProjectInput {
                    name: Some("Beta".to_string()),
                    expected_revision: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.revision, 2);
        assert!(matches!(
            store.update(
                Some("alice"),
                &created.id,
                UpdateProjectInput {
                    name: Some("Stale".to_string()),
                    expected_revision: Some(1),
                    ..Default::default()
                }
            ),
            Err(ProjectError::Conflict { expected: 1, actual: 2, .. })
        ));
        assert_eq!(store.get(Some("alice"), &created.id).unwrap().name, "Beta");

        // Future schema version is rejected without touching the file.
        let future_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(future_dir.path().join("projects")).unwrap();
        fs::write(
            future_dir.path().join("projects/registry.json"),
            r#"{"schemaVersion":99,"projects":[]}"#,
        )
        .unwrap();
        assert!(matches!(
            ProjectStore::new(future_dir.path()).list(None, true),
            Err(ProjectError::UnsupportedSchema(99))
        ));
    }

    #[test]
    fn owners_are_isolated_and_cannot_enumerate_each_other() {
        let base = tempfile::tempdir().unwrap();
        let proj_dir = tempfile::tempdir().unwrap();
        let store = ProjectStore::new(base.path());

        let a = store
            .create(
                Some("alice"),
                CreateProjectInput {
                    canonical_dir: proj_dir.path().to_string_lossy().into_owned(),
                    name: Some("Alice".to_string()),
                    description: None,
                },
            )
            .unwrap();
        let b = store
            .create(
                Some("bob"),
                CreateProjectInput {
                    canonical_dir: proj_dir.path().to_string_lossy().into_owned(),
                    name: Some("Bob".to_string()),
                    description: None,
                },
            )
            .unwrap();
        assert_ne!(a.id, b.id);
        assert!(matches!(store.get(Some("bob"), &a.id), Err(ProjectError::NotFound(_))));
        assert!(matches!(
            store.update(
                Some("bob"),
                &a.id,
                UpdateProjectInput { archived: Some(true), ..Default::default() }
            ),
            Err(ProjectError::NotFound(_))
        ));
        assert!(!store.get(Some("alice"), &a.id).unwrap().archived);
    }

    #[test]
    fn find_by_canonical_dir_respects_owner_and_archive_state() {
        let base = tempfile::tempdir().unwrap();
        let proj_dir = tempfile::tempdir().unwrap();
        let store = ProjectStore::new(base.path());
        let created = store
            .create(
                Some("alice"),
                CreateProjectInput {
                    canonical_dir: proj_dir.path().to_string_lossy().into_owned(),
                    name: Some("Alpha".to_string()),
                    description: None,
                },
            )
            .unwrap();
        let archived = store
            .update(
                Some("alice"),
                &created.id,
                UpdateProjectInput {
                    archived: Some(true),
                    expected_revision: Some(created.revision),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(archived.archived);
        assert!(archived.archived_at.is_some());
        assert_eq!(archived.revision, created.revision + 1);

        // Idempotent archive does not bump revision.
        let same = store
            .update(
                Some("alice"),
                &created.id,
                UpdateProjectInput { archived: Some(true), ..Default::default() },
            )
            .unwrap();
        assert_eq!(same.revision, archived.revision);

        // Reload from disk preserves archive state and owner scoping.
        let reloaded = ProjectStore::new(base.path());
        let found =
            reloaded.find_by_canonical_dir(Some("alice"), &created.canonical_dir).unwrap().unwrap();
        assert!(found.archived);
        assert!(
            reloaded.find_by_canonical_dir(Some("bob"), &created.canonical_dir).unwrap().is_none()
        );

        // Hidden from default list, visible with include_archived = true.
        assert!(reloaded.list(Some("alice"), false).unwrap().is_empty());
        assert_eq!(reloaded.list(Some("alice"), true).unwrap().len(), 1);

        // Restore clears archived_at and persists.
        let restored = reloaded
            .update(
                Some("alice"),
                &created.id,
                UpdateProjectInput {
                    archived: Some(false),
                    expected_revision: Some(found.revision),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!restored.archived);
        assert!(restored.archived_at.is_none());
        assert_eq!(reloaded.list(Some("alice"), false).unwrap().len(), 1);
    }

    #[test]
    fn project_config_validates_inherits_and_persists() {
        let base = tempfile::tempdir().unwrap();
        let proj_dir = tempfile::tempdir().unwrap();
        let store = ProjectStore::new(base.path());
        let created = store
            .create(
                Some("alice"),
                CreateProjectInput {
                    canonical_dir: proj_dir.path().to_string_lossy().into_owned(),
                    name: Some("Configured".to_string()),
                    description: None,
                },
            )
            .unwrap();

        // Rejects secret-like values and path traversal references.
        assert!(
            validate_project_config(&ProjectConfig {
                default_provider: Some("sk-secret-value".to_string()),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            validate_project_config(&ProjectConfig {
                skills: Some(vec!["../escape".to_string()]),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            validate_project_config(&ProjectConfig {
                mcp_servers: Some(vec!["bad/name".to_string()]),
                ..Default::default()
            })
            .is_err()
        );

        // Valid config persists across reload and bumps revision.
        let cfg = ProjectConfig {
            instructions: Some("Prefer concise diffs.".to_string()),
            skills: Some(vec!["lint".to_string(), "lint".to_string(), "test".to_string()]),
            mcp_servers: Some(vec!["github".to_string()]),
            default_provider: Some("anthropic".to_string()),
            default_model: Some("claude-sonnet".to_string()),
        };
        let updated = store
            .update(
                Some("alice"),
                &created.id,
                UpdateProjectInput {
                    config: Some(cfg),
                    expected_revision: Some(created.revision),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.revision, created.revision + 1);
        let reloaded = ProjectStore::new(base.path()).get(Some("alice"), &created.id).unwrap();
        let stored = reloaded.config.as_ref().unwrap();
        assert_eq!(stored.skills.as_deref(), Some(&["lint".to_string(), "test".to_string()][..]));

        // Inheritance precedence: explicit > project > global.
        let global = ProjectConfig {
            instructions: Some("Global rule".to_string()),
            default_provider: Some("openai".to_string()),
            default_model: Some("gpt-global".to_string()),
            ..Default::default()
        };
        let explicit = ProjectConfig {
            default_model: Some("explicit-model".to_string()),
            ..Default::default()
        };
        let resolved = resolve_project_config(&explicit, Some(stored), &global);
        assert_eq!(resolved.default_model.as_deref(), Some("explicit-model"));
        assert_eq!(resolved.default_provider.as_deref(), Some("anthropic"));
        assert_eq!(resolved.instructions.as_deref(), Some("Prefer concise diffs."));
    }
}
