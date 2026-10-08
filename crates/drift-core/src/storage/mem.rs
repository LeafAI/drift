//! An in-memory [`SessionBackend`], for tests.
//!
//! It exists to keep the traits honest: it shares no code with the filesystem
//! backend and has no directories, so a trait method that only makes sense for
//! files cannot hide behind it. It runs the same [`super::conformance`] cases.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::{
    LoadedMessages, SessionBackend, SessionStorage, entry_from_parts, is_safe_component,
    unsafe_component_error,
};
use crate::CoreError;
use crate::persistence::{ProviderIoEvent, SessionListEntry, SessionMetadata, TrajectoryEvent};
use crate::plan::PlanItem;

#[derive(Default)]
struct State {
    metadata: Option<SessionMetadata>,
    messages: LoadedMessages,
    messages_saved_at: Option<DateTime<Utc>>,
    created_at: Option<DateTime<Utc>>,
    plan: Vec<PlanItem>,
    trajectory: Vec<TrajectoryEvent>,
    changes: Vec<serde_json::Value>,
    children: Vec<(String, Arc<MemStorage>)>,
}

/// One in-memory session.
pub struct MemStorage {
    state: Mutex<State>,
}

impl std::fmt::Debug for MemStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MemStorage")
    }
}

impl MemStorage {
    fn new(metadata: &SessionMetadata) -> Arc<Self> {
        let state = State {
            metadata: Some(metadata.clone()),
            created_at: Some(Utc::now()),
            ..State::default()
        };
        Arc::new(Self { state: Mutex::new(state) })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic in another test thread must not poison every later read.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[async_trait]
impl SessionStorage for MemStorage {
    async fn write_metadata(&self, metadata: &SessionMetadata) -> Result<(), CoreError> {
        self.lock().metadata = Some(metadata.clone());
        Ok(())
    }

    async fn load_metadata(&self) -> Result<SessionMetadata, CoreError> {
        self.lock()
            .metadata
            .clone()
            .ok_or_else(|| CoreError::MemoryError("Failed to read metadata".to_string()))
    }

    async fn save_messages(&self, m: LoadedMessages) -> Result<(), CoreError> {
        let mut state = self.lock();
        state.messages = m;
        state.messages_saved_at = Some(Utc::now());
        Ok(())
    }

    async fn load_messages(&self) -> Result<LoadedMessages, CoreError> {
        Ok(self.lock().messages.clone())
    }

    async fn save_plan(&self, plan: Vec<PlanItem>) -> Result<(), CoreError> {
        self.lock().plan = plan;
        Ok(())
    }

    async fn load_plan(&self) -> Result<Vec<PlanItem>, CoreError> {
        Ok(self.lock().plan.clone())
    }

    async fn append_event(&self, event: TrajectoryEvent) -> Result<(), CoreError> {
        self.lock().trajectory.push(event);
        Ok(())
    }

    async fn load_trajectory(&self) -> Result<Vec<TrajectoryEvent>, CoreError> {
        Ok(self.lock().trajectory.clone())
    }

    async fn append_change(&self, record: serde_json::Value) -> Result<(), CoreError> {
        self.lock().changes.push(record);
        Ok(())
    }

    async fn load_changes(&self) -> Vec<serde_json::Value> {
        self.lock().changes.clone()
    }

    async fn last_activity_at(&self) -> Option<DateTime<Utc>> {
        let state = self.lock();
        state.messages_saved_at.or(state.created_at)
    }

    fn artifact_dir(&self) -> Option<PathBuf> {
        None
    }

    async fn append_io_event(&self, _event: ProviderIoEvent) -> Result<(), CoreError> {
        Ok(())
    }
}

#[derive(Default)]
struct Catalogue {
    /// (project, id) -> session
    sessions: HashMap<(String, String), Arc<MemStorage>>,
}

/// A catalogue of [`MemStorage`] sessions.
#[derive(Default)]
pub struct MemBackend {
    catalogue: Mutex<Catalogue>,
}

impl MemBackend {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Catalogue> {
        self.catalogue.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn find(&self, hint: &str, id: &str) -> Option<Arc<MemStorage>> {
        if !is_safe_component(id) {
            return None;
        }
        let cat = self.lock();
        cat.sessions
            .get(&(hint.to_string(), id.to_string()))
            .or_else(|| cat.sessions.iter().find(|((_, sid), _)| sid == id).map(|(_, s)| s))
            .cloned()
    }
}

#[async_trait]
impl SessionBackend for MemBackend {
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
        let mut cat = self.lock();
        let key = (project.to_string(), id.to_string());
        // Creating again re-opens: the metadata is replaced, the rest is kept.
        if let Some(existing) = cat.sessions.get(&key) {
            existing.lock().metadata = Some(metadata.clone());
            return Ok(existing.clone());
        }
        let session = MemStorage::new(metadata);
        cat.sessions.insert(key, session.clone());
        Ok(session)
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
        // The parent handle came from this backend; find it by identity.
        let parent_ptr = parent as *const dyn SessionStorage as *const ();
        let parent = {
            let cat = self.lock();
            let mut all: Vec<Arc<MemStorage>> = cat.sessions.values().cloned().collect();
            let mut found = None;
            while let Some(s) = all.pop() {
                if Arc::as_ptr(&s) as *const () == parent_ptr {
                    found = Some(s);
                    break;
                }
                all.extend(s.lock().children.iter().map(|(_, c)| c.clone()));
            }
            found
        }
        .ok_or_else(|| CoreError::MemoryError("unknown parent session".to_string()))?;
        let child = MemStorage::new(metadata);
        parent.lock().children.push((id.to_string(), child.clone()));
        Ok(child)
    }

    async fn lookup(
        &self,
        project_hint: &str,
        id: &str,
    ) -> Result<Option<Arc<dyn SessionStorage>>, CoreError> {
        Ok(self.find(project_hint, id).map(|s| s as Arc<dyn SessionStorage>))
    }

    async fn list(&self, project: Option<&str>) -> Result<Vec<SessionListEntry>, CoreError> {
        let sessions: Vec<Arc<MemStorage>> = {
            let cat = self.lock();
            cat.sessions
                .iter()
                .filter(|((p, _), _)| project.is_none_or(|want| p == want))
                .map(|(_, s)| s.clone())
                .collect()
        };
        let mut entries = Vec::new();
        for s in sessions {
            let Ok(metadata) = s.load_metadata().await else { continue };
            let loaded = s.load_messages().await.unwrap_or_default();
            entries.push(entry_from_parts(metadata, s.last_activity_at().await, &loaded));
        }
        Ok(entries)
    }

    async fn delete(&self, project_hint: &str, id: &str) -> Result<bool, CoreError> {
        if !is_safe_component(id) {
            return Ok(false);
        }
        let mut cat = self.lock();
        let key = if cat.sessions.contains_key(&(project_hint.to_string(), id.to_string())) {
            Some((project_hint.to_string(), id.to_string()))
        } else {
            cat.sessions.keys().find(|(_, sid)| sid == id).cloned()
        };
        Ok(key.and_then(|k| cat.sessions.remove(&k)).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::conformance;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_in_memory_backend_meets_the_conformance_suite() {
        conformance::run_all(|| (Arc::new(MemBackend::new()) as Arc<dyn SessionBackend>, ())).await;
    }

    #[test]
    fn the_suite_has_the_cases_it_is_supposed_to_have() {
        assert_eq!(conformance::case_names().len(), 21);
    }
}
