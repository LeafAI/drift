//! The filesystem backend: the layout drift has always used, unchanged.
//!
//! `<base>/sessions/<project>/<id>/{metadata.json, messages.json, plan.jsonl,
//! trajectory.jsonl, changes.jsonl, io.jsonl, ...}`, with sub-sessions nested
//! under `<parent>/delegations/<id>/`. This is a thin async shell over
//! [`SessionStore`], which keeps doing all the file work (atomic writes,
//! owner-only change files, tolerant readers); every call runs on the blocking
//! pool exactly as the session manager did before.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::{
    LoadedMessages, SessionBackend, SessionStorage, entry_from_parts, is_safe_component,
    unsafe_component_error,
};
use crate::CoreError;
use crate::persistence::{
    ProviderIoEvent, SessionListEntry, SessionMetadata, SessionStore, TrajectoryEvent,
};
use crate::plan::PlanItem;

/// Runs `work` on the blocking pool; a panic in it becomes an error.
async fn blocking<T, F>(work: F) -> Result<T, CoreError>
where
    F: FnOnce() -> Result<T, CoreError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| CoreError::MemoryError(format!("persistence task panicked: {e}")))?
}

/// One session's directory.
///
/// Writes through one handle (and its clones) are serialised by `writes`: the
/// underlying files are appended to and rewritten without any locking of their
/// own, and an interleaved append would tear a JSON line. The session manager
/// has always serialised a session's writes itself; this makes the handle safe
/// on its own so the trait can promise it to every caller.
#[derive(Debug, Clone)]
pub struct FsStorage {
    store: Arc<SessionStore>,
    writes: Arc<std::sync::Mutex<()>>,
}

impl FsStorage {
    fn new(store: SessionStore) -> Self {
        Self { store: Arc::new(store), writes: Arc::new(std::sync::Mutex::new(())) }
    }

    /// Runs a write on the blocking pool while holding this session's write lock.
    async fn write<T, F>(&self, work: F) -> Result<T, CoreError>
    where
        F: FnOnce(&SessionStore) -> Result<T, CoreError> + Send + 'static,
        T: Send + 'static,
    {
        let (store, writes) = (self.store.clone(), self.writes.clone());
        blocking(move || {
            // A panic in an earlier write must not wedge the session for good.
            let _held = writes.lock().unwrap_or_else(|p| p.into_inner());
            work(&store)
        })
        .await
    }
}

#[async_trait]
impl SessionStorage for FsStorage {
    async fn write_metadata(&self, metadata: &SessionMetadata) -> Result<(), CoreError> {
        let metadata = metadata.clone();
        self.write(move |store| store.write_metadata(&metadata)).await
    }

    async fn load_metadata(&self) -> Result<SessionMetadata, CoreError> {
        let store = self.store.clone();
        blocking(move || store.load_metadata()).await
    }

    async fn save_messages(&self, m: LoadedMessages) -> Result<(), CoreError> {
        self.write(move |store| store.save_messages(&m.messages, &m.compactable, &m.times)).await
    }

    async fn load_messages(&self) -> Result<LoadedMessages, CoreError> {
        let store = self.store.clone();
        blocking(move || {
            let (messages, compactable, times) = store.load_messages()?;
            Ok(LoadedMessages { messages, compactable, times })
        })
        .await
    }

    async fn save_plan(&self, plan: Vec<PlanItem>) -> Result<(), CoreError> {
        self.write(move |store| store.save_plan(&plan)).await
    }

    async fn load_plan(&self) -> Result<Vec<PlanItem>, CoreError> {
        let store = self.store.clone();
        blocking(move || store.load_plan()).await
    }

    async fn append_event(&self, event: TrajectoryEvent) -> Result<(), CoreError> {
        self.write(move |store| store.append_event(&event)).await
    }

    async fn load_trajectory(&self) -> Result<Vec<TrajectoryEvent>, CoreError> {
        let store = self.store.clone();
        blocking(move || store.load_trajectory()).await
    }

    async fn append_change(&self, record: serde_json::Value) -> Result<(), CoreError> {
        self.write(move |store| store.append_change(&record)).await
    }

    async fn load_changes(&self) -> Vec<serde_json::Value> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.load_changes()).await.unwrap_or_default()
    }

    async fn last_activity_at(&self) -> Option<DateTime<Utc>> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.last_activity_at()).await.ok().flatten()
    }

    fn artifact_dir(&self) -> Option<PathBuf> {
        Some(self.store.session_dir().to_path_buf())
    }

    async fn append_io_event(&self, event: ProviderIoEvent) -> Result<(), CoreError> {
        self.write(move |store| store.append_io_event(&event)).await
    }
}

/// Sessions under `<base>/sessions/`.
#[derive(Debug, Clone)]
pub struct FsBackend {
    base_dir: PathBuf,
}

impl FsBackend {
    /// `base_dir` is the drift home (`~/.drift`); sessions live in its `sessions/`.
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self { base_dir: base_dir.into() }
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Finds `id` under `hint` first, then under every project. Pure.
    fn find(base: &Path, hint: &str, id: &str) -> Option<SessionStore> {
        if !is_safe_component(id) {
            return None;
        }
        if is_safe_component(hint) {
            let primary = SessionStore::open(base, hint, id);
            if primary.load_metadata().is_ok() {
                return Some(primary);
            }
        }
        SessionStore::list_projects(base).ok()?.into_iter().find_map(|project| {
            if !is_safe_component(&project) {
                return None;
            }
            let store = SessionStore::open(base, &project, id);
            store.load_metadata().is_ok().then_some(store)
        })
    }

    fn entries_for_project(base: &Path, project: &str) -> Result<Vec<SessionListEntry>, CoreError> {
        let mut entries = Vec::new();
        for id in SessionStore::list_sessions(base, project)? {
            // Read-only: `open`, not `new`, so listing never creates anything.
            let store = SessionStore::open(base, project, &id);
            let Ok(metadata) = store.load_metadata() else { continue };
            let last_activity_at = store.last_activity_at();
            let (messages, compactable, times) = store.load_messages().unwrap_or_default();
            entries.push(entry_from_parts(
                metadata,
                last_activity_at,
                &LoadedMessages { messages, compactable, times },
            ));
        }
        Ok(entries)
    }
}

#[async_trait]
impl SessionBackend for FsBackend {
    async fn create(
        &self,
        project: &str,
        id: &str,
        metadata: &SessionMetadata,
    ) -> Result<Arc<dyn SessionStorage>, CoreError> {
        if !is_safe_component(project) {
            return Err(unsafe_component_error("project", project));
        }
        if !is_safe_component(id) {
            return Err(unsafe_component_error("session id", id));
        }
        let (base, project, id, metadata) =
            (self.base_dir.clone(), project.to_string(), id.to_string(), metadata.clone());
        blocking(move || {
            let store = SessionStore::new(&base, &project, &id)?;
            store.init_metadata(&metadata)?;
            Ok(Arc::new(FsStorage::new(store)) as Arc<dyn SessionStorage>)
        })
        .await
    }

    async fn create_child(
        &self,
        parent: &dyn SessionStorage,
        id: &str,
        metadata: &SessionMetadata,
    ) -> Result<Arc<dyn SessionStorage>, CoreError> {
        if !is_safe_component(id) {
            return Err(unsafe_component_error("session id", id));
        }
        let parent_dir = parent.artifact_dir().ok_or_else(|| {
            CoreError::MemoryError("the parent session has no directory to nest under".to_string())
        })?;
        let (id, metadata) = (id.to_string(), metadata.clone());
        blocking(move || {
            let store = SessionStore::new_nested_under(&parent_dir, &id)?;
            store.init_metadata(&metadata)?;
            Ok(Arc::new(FsStorage::new(store)) as Arc<dyn SessionStorage>)
        })
        .await
    }

    async fn lookup(
        &self,
        project_hint: &str,
        id: &str,
    ) -> Result<Option<Arc<dyn SessionStorage>>, CoreError> {
        let (base, hint, id) = (self.base_dir.clone(), project_hint.to_string(), id.to_string());
        blocking(move || {
            Ok(Self::find(&base, &hint, &id)
                .map(|store| Arc::new(FsStorage::new(store)) as Arc<dyn SessionStorage>))
        })
        .await
    }

    async fn list(&self, project: Option<&str>) -> Result<Vec<SessionListEntry>, CoreError> {
        let (base, project) = (self.base_dir.clone(), project.map(str::to_string));
        blocking(move || match project {
            Some(p) if !is_safe_component(&p) => Ok(Vec::new()),
            Some(p) => Self::entries_for_project(&base, &p),
            None => {
                let mut all = Vec::new();
                for p in SessionStore::list_projects(&base)? {
                    all.extend(Self::entries_for_project(&base, &p)?);
                }
                Ok(all)
            }
        })
        .await
    }

    async fn delete(&self, project_hint: &str, id: &str) -> Result<bool, CoreError> {
        let (base, hint, id) = (self.base_dir.clone(), project_hint.to_string(), id.to_string());
        blocking(move || {
            if !is_safe_component(&id) {
                return Ok(false);
            }
            // The hinted directory counts as the session even without readable
            // metadata (a half-written one must still be removable); only the
            // fallback search needs metadata, as it always did.
            let primary = is_safe_component(&hint)
                .then(|| base.join("sessions").join(&hint).join(&id))
                .filter(|dir| dir.exists());
            let dir = match primary {
                Some(dir) => dir,
                None => match Self::find(&base, &hint, &id) {
                    Some(store) => store.session_dir().to_path_buf(),
                    None => return Ok(false),
                },
            };
            std::fs::remove_dir_all(&dir).map_err(|e| {
                CoreError::MemoryError(format!("Failed to delete session directory {dir:?}: {e}"))
            })?;
            Ok(true)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::conformance;

    fn backend() -> (Arc<dyn SessionBackend>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        (Arc::new(FsBackend::new(dir.path())) as Arc<dyn SessionBackend>, dir)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_filesystem_backend_meets_the_conformance_suite() {
        conformance::run_all(backend).await;
    }

    fn meta(project: &str, id: &str) -> SessionMetadata {
        SessionMetadata {
            id: id.to_string(),
            name: "n".to_string(),
            created_at: "2026-01-02T03:04:05+00:00".to_string(),
            model: None,
            status: crate::persistence::SessionStatus::Active,
            project_name: project.to_string(),
            mode: None,
            config: Default::default(),
            cwd: None,
            project_id: None,
            owner: None,
        }
    }

    /// The layout is a contract with every drift ever installed and with tools
    /// that read `~/.drift/sessions` directly, so pin it: these are the files
    /// the backend writes, and the backend reads what the old store wrote.
    #[tokio::test]
    async fn the_on_disk_layout_is_the_established_one() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FsBackend::new(dir.path());
        let s = backend.create("proj", "s1", &meta("proj", "s1")).await.unwrap();
        s.save_messages(LoadedMessages::default()).await.unwrap();
        s.save_plan(Vec::new()).await.unwrap();
        s.append_event(TrajectoryEvent::User { timestamp: "t".into(), content: "c".into() })
            .await
            .unwrap();
        s.append_change(serde_json::json!({"a": 1})).await.unwrap();

        let session_dir = dir.path().join("sessions/proj/s1");
        assert_eq!(s.artifact_dir().as_deref(), Some(session_dir.as_path()));
        let mut files: Vec<String> = std::fs::read_dir(&session_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        assert_eq!(
            files,
            ["changes.jsonl", "messages.json", "metadata.json", "plan.jsonl", "trajectory.jsonl"]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                std::fs::metadata(session_dir.join("changes.jsonl")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "file contents stay owner-only");
        }
    }

    #[tokio::test]
    async fn sessions_written_by_the_existing_store_are_found_and_readable() {
        let dir = tempfile::tempdir().unwrap();
        let old = SessionStore::new(dir.path(), "proj", "old1").unwrap();
        old.init_metadata(&meta("proj", "old1")).unwrap();
        old.append_event(&TrajectoryEvent::User { timestamp: "t".into(), content: "hi".into() })
            .unwrap();
        old.save_plan(&[PlanItem {
            id: 3,
            order: 0,
            content: "p".into(),
            status: crate::plan::PlanItemStatus::Open,
        }])
        .unwrap();

        let backend = FsBackend::new(dir.path());
        let found = backend.lookup("elsewhere", "old1").await.unwrap().expect("found");
        assert_eq!(found.load_metadata().await.unwrap().id, "old1");
        assert_eq!(found.load_trajectory().await.unwrap().len(), 1);
        assert_eq!(found.load_plan().await.unwrap()[0].id, 3);
        assert_eq!(backend.list(None).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_miss_creates_no_directory_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FsBackend::new(dir.path());
        assert!(backend.lookup("proj", "ghost").await.unwrap().is_none());
        assert!(backend.list(None).await.unwrap().is_empty());
        assert!(!backend.delete("proj", "ghost").await.unwrap());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "not even sessions/");
    }

    #[tokio::test]
    async fn a_half_written_session_with_no_metadata_can_still_be_deleted_from_its_project() {
        let dir = tempfile::tempdir().unwrap();
        let half = dir.path().join("sessions/proj/half");
        std::fs::create_dir_all(&half).unwrap();
        std::fs::write(half.join("messages.json"), "[").unwrap();
        let backend = FsBackend::new(dir.path());
        assert!(
            backend.lookup("proj", "half").await.unwrap().is_none(),
            "unreadable, so not a session"
        );
        assert!(backend.delete("proj", "half").await.unwrap(), "but it can be cleaned up");
        assert!(!half.exists());
    }

    #[tokio::test]
    async fn a_delegation_lives_inside_its_parents_directory_and_goes_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FsBackend::new(dir.path());
        let parent = backend.create("proj", "p", &meta("proj", "p")).await.unwrap();
        let child =
            backend.create_child(parent.as_ref(), "1", &meta("p/delegations", "1")).await.unwrap();
        let child_dir = dir.path().join("sessions/proj/p/delegations/1");
        assert_eq!(child.artifact_dir().as_deref(), Some(child_dir.as_path()));
        assert!(child_dir.join("metadata.json").is_file());
        assert!(backend.delete("proj", "p").await.unwrap());
        assert!(!child_dir.exists(), "deleting the parent deletes the delegation");
    }
}
