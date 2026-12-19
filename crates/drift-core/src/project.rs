//! First-class, session-independent project registry.
//!
//! Projects are stored under `<base_dir>/projects/registry.json` as a
//! schema-versioned JSON envelope, independent of any session directory.
//! All mutations serialize across threads (`Mutex`) and processes
//! (`std::fs::File::lock`), then rewrite the file atomically via
//! [`crate::persistence::atomic_write`].

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::persistence::atomic_write;

/// Current on-disk schema version for `projects/registry.json`.
pub const PROJECT_SCHEMA_VERSION: u32 = 1;

const MAX_NAME_LEN: usize = 120;
const MAX_DESCRIPTION_LEN: usize = 2000;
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

    #[error("unsupported project registry schema version: {0}")]
    UnsupportedSchema(u32),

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

    /// Creates a new project record atomically. Enforces uniqueness of the
    /// canonicalized directory within `owner` scope.
    pub fn create(
        &self,
        owner: Option<&str>,
        input: CreateProjectInput,
    ) -> Result<Project, ProjectError> {
        let raw_dir = input.canonical_dir.trim();
        if raw_dir.is_empty() {
            return Err(ProjectError::InvalidInput("directory is required".to_string()));
        }
        let canonical_path = fs::canonicalize(raw_dir).map_err(|e| {
            ProjectError::InvalidInput(format!("directory is unavailable: {raw_dir} ({e})"))
        })?;
        let meta = fs::metadata(&canonical_path).map_err(|e| {
            ProjectError::InvalidInput(format!("cannot stat directory: {raw_dir} ({e})"))
        })?;
        if !meta.is_dir() {
            return Err(ProjectError::InvalidInput("path must be a directory".to_string()));
        }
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
        };
        envelope.projects.push(project.clone());
        self.write_unlocked(&envelope)?;
        Ok(project)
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

        let _mem = self.guard.lock().unwrap_or_else(|p| p.into_inner());
        let _file_lock = self.lock_exclusive()?;
        let mut envelope = self.read_unlocked()?;
        let Some(project) =
            envelope.projects.iter_mut().find(|p| p.id == id && p.owner.as_deref() == owner)
        else {
            return Err(ProjectError::NotFound(id.to_string()));
        };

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

        if changed {
            project.updated_at = Utc::now();
            let updated = project.clone();
            self.write_unlocked(&envelope)?;
            Ok(updated)
        } else {
            Ok(project.clone())
        }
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
        if !self.registry_path.exists() {
            return Ok(RegistryEnvelope::default());
        }
        let bytes = fs::read(&self.registry_path)?;
        let envelope: RegistryEnvelope = serde_json::from_slice(&bytes)?;
        if envelope.schema_version != PROJECT_SCHEMA_VERSION {
            return Err(ProjectError::UnsupportedSchema(envelope.schema_version));
        }
        Ok(envelope)
    }

    fn write_unlocked(&self, envelope: &RegistryEnvelope) -> Result<(), ProjectError> {
        self.ensure_dir()?;
        let json = serde_json::to_vec_pretty(envelope)?;
        atomic_write(&self.registry_path, &json)?;
        set_file_mode_private(&self.registry_path);
        Ok(())
    }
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
        assert_eq!(created.owner.as_deref(), Some("alice"));
        assert_eq!(created.canonical_dir, canonical);
        assert_eq!(created.name, "Alpha");
        assert_eq!(created.description, "First project");
        assert!(!created.archived);
        assert!(created.archived_at.is_none());

        // Reopen store from scratch (simulates restart).
        let reopened = ProjectStore::new(base.path());
        let fetched = reopened.get(Some("alice"), &created.id).unwrap();
        assert_eq!(fetched, created);
        let listed = reopened.list(Some("alice"), false).unwrap();
        assert_eq!(listed, vec![created]);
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
    fn owners_are_isolated_and_cannot_enumerate_each_other() {
        let base = tempfile::tempdir().unwrap();
        let proj_dir = tempfile::tempdir().unwrap();
        let store = ProjectStore::new(base.path());

        let alice_proj = store
            .create(
                Some("alice"),
                CreateProjectInput {
                    canonical_dir: proj_dir.path().to_string_lossy().into_owned(),
                    name: Some("Alice Project".to_string()),
                    description: None,
                },
            )
            .unwrap();

        // Same canonical dir is allowed for a different owner.
        let bob_proj = store
            .create(
                Some("bob"),
                CreateProjectInput {
                    canonical_dir: proj_dir.path().to_string_lossy().into_owned(),
                    name: Some("Bob Project".to_string()),
                    description: None,
                },
            )
            .unwrap();

        assert_ne!(alice_proj.id, bob_proj.id);
        assert_eq!(store.list(Some("alice"), true).unwrap(), vec![alice_proj.clone()]);
        assert_eq!(store.list(Some("bob"), true).unwrap(), vec![bob_proj.clone()]);
        assert!(store.list(None, true).unwrap().is_empty());

        // Cross-owner get/update fail with NotFound.
        assert!(matches!(store.get(Some("bob"), &alice_proj.id), Err(ProjectError::NotFound(_))));
        assert!(matches!(
            store.update(
                Some("bob"),
                &alice_proj.id,
                UpdateProjectInput { name: Some("Hijacked".to_string()), ..Default::default() }
            ),
            Err(ProjectError::NotFound(_))
        ));
        assert_eq!(store.get(Some("alice"), &alice_proj.id).unwrap().name, "Alice Project");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_real_path_resolve_to_same_canonical_directory() {
        let base = tempfile::tempdir().unwrap();
        let real = tempfile::tempdir().unwrap();
        let link_parent = tempfile::tempdir().unwrap();
        let link = link_parent.path().join("alias");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();

        let store = ProjectStore::new(base.path());
        store
            .create(
                None,
                CreateProjectInput {
                    canonical_dir: real.path().to_string_lossy().into_owned(),
                    name: None,
                    description: None,
                },
            )
            .unwrap();
        let err = store
            .create(
                None,
                CreateProjectInput {
                    canonical_dir: link.to_string_lossy().into_owned(),
                    name: None,
                    description: None,
                },
            )
            .unwrap_err();
        assert!(matches!(err, ProjectError::DuplicateDirectory(_)));
    }

    #[test]
    fn update_and_archive_filter_behavior() {
        let base = tempfile::tempdir().unwrap();
        let proj_dir = tempfile::tempdir().unwrap();
        let store = ProjectStore::new(base.path());

        let p = store
            .create(
                Some("alice"),
                CreateProjectInput {
                    canonical_dir: proj_dir.path().to_string_lossy().into_owned(),
                    name: Some("Initial".to_string()),
                    description: None,
                },
            )
            .unwrap();

        let archived = store
            .update(
                Some("alice"),
                &p.id,
                UpdateProjectInput {
                    name: Some("Renamed".to_string()),
                    description: Some("Updated desc".to_string()),
                    archived: Some(true),
                },
            )
            .unwrap();
        assert_eq!(archived.name, "Renamed");
        assert_eq!(archived.description, "Updated desc");
        assert!(archived.archived);
        assert!(archived.archived_at.is_some());
        assert!(store.list(Some("alice"), false).unwrap().is_empty());
        assert_eq!(store.list(Some("alice"), true).unwrap().len(), 1);

        let restored = store
            .update(
                Some("alice"),
                &p.id,
                UpdateProjectInput { archived: Some(false), ..Default::default() },
            )
            .unwrap();
        assert!(!restored.archived);
        assert!(restored.archived_at.is_none());
        assert_eq!(store.list(Some("alice"), false).unwrap().len(), 1);
    }

    #[test]
    fn unsupported_schema_version_is_rejected() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("projects");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("registry.json"), r#"{"schemaVersion":99,"projects":[]}"#).unwrap();

        let store = ProjectStore::new(base.path());
        assert!(matches!(store.list(None, true), Err(ProjectError::UnsupportedSchema(99))));
    }

    #[test]
    fn invalid_inputs_are_rejected() {
        let base = tempfile::tempdir().unwrap();
        let proj_dir = tempfile::tempdir().unwrap();
        let file_path = proj_dir.path().join("file.txt");
        fs::write(&file_path, "hi").unwrap();
        let store = ProjectStore::new(base.path());

        assert!(matches!(
            store.create(
                None,
                CreateProjectInput {
                    canonical_dir: proj_dir.path().join("missing").to_string_lossy().into_owned(),
                    ..Default::default()
                },
            ),
            Err(ProjectError::InvalidInput(_))
        ));
        assert!(matches!(
            store.create(
                None,
                CreateProjectInput {
                    canonical_dir: file_path.to_string_lossy().into_owned(),
                    ..Default::default()
                },
            ),
            Err(ProjectError::InvalidInput(_))
        ));
        assert!(matches!(
            store.create(
                None,
                CreateProjectInput {
                    canonical_dir: proj_dir.path().to_string_lossy().into_owned(),
                    name: Some("   ".to_string()),
                    ..Default::default()
                },
            ),
            Err(ProjectError::InvalidInput(_))
        ));
    }
}
