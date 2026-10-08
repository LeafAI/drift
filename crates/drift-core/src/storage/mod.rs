//! Where a session's durable state lives.
//!
//! [`SessionBackend`] is the catalogue (create, find, list, delete) and
//! [`SessionStorage`] is one session's handle (messages, plan, trajectory,
//! file changes). [`FsBackend`] keeps the long-standing
//! `~/.drift/sessions/<project>/<id>/` layout byte for byte; other backends
//! (a database, for the multi-user server) implement the same two traits and
//! are held to the same [`conformance`] cases.
//!
//! Large, append-heavy or tool-facing artefacts -- the provider I/O log,
//! `drift.log`, spilled tool output -- are deliberately not part of the
//! trait: they stay plain files under [`SessionStorage::artifact_dir`], so a
//! sandboxed worker can reach them without a database connection.

use std::path::PathBuf;
use std::sync::Arc;

use aisdk::core::messages::Message;
use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::CoreError;
use crate::persistence::{ProviderIoEvent, SessionListEntry, SessionMetadata, TrajectoryEvent};
use crate::plan::PlanItem;

#[cfg(any(test, feature = "test-support"))]
pub mod conformance;
mod fs;
#[cfg(any(test, feature = "test-support"))]
pub mod mem;

pub use fs::FsBackend;

/// A session's message history with the two parallel arrays that travel with it.
///
/// The three vectors are always the same length: `compactable[i]` and
/// `times[i]` describe `messages[i]`.
#[derive(Debug, Clone, Default)]
pub struct LoadedMessages {
    pub messages: Vec<Message>,
    pub compactable: Vec<bool>,
    pub times: Vec<DateTime<Utc>>,
}

/// One session's durable state.
#[async_trait]
pub trait SessionStorage: Send + Sync + std::fmt::Debug {
    async fn write_metadata(&self, metadata: &SessionMetadata) -> Result<(), CoreError>;
    async fn load_metadata(&self) -> Result<SessionMetadata, CoreError>;

    /// Replaces the whole history. Takes ownership because every caller has
    /// just snapshotted the vectors for exactly this call.
    async fn save_messages(&self, messages: LoadedMessages) -> Result<(), CoreError>;
    /// The stored history; empty (not an error) for a session that has none yet.
    async fn load_messages(&self) -> Result<LoadedMessages, CoreError>;

    async fn save_plan(&self, plan: Vec<PlanItem>) -> Result<(), CoreError>;
    async fn load_plan(&self) -> Result<Vec<PlanItem>, CoreError>;

    async fn append_event(&self, event: TrajectoryEvent) -> Result<(), CoreError>;
    async fn load_trajectory(&self) -> Result<Vec<TrajectoryEvent>, CoreError>;

    /// Appends one file-change record (before/after text of a tool's write).
    async fn append_change(&self, record: serde_json::Value) -> Result<(), CoreError>;
    /// Oldest first. A record that cannot be read is skipped, and a session
    /// with none yields an empty list: an old session must always reload.
    async fn load_changes(&self) -> Vec<serde_json::Value>;

    /// When the conversation last changed: the last save of the history, or
    /// failing that the creation of the session. `None` if unknown.
    async fn last_activity_at(&self) -> Option<DateTime<Utc>>;

    /// A directory for this session's file artefacts, if the backend has one.
    fn artifact_dir(&self) -> Option<PathBuf>;

    /// Appends a provider request/response record to the session's I/O log.
    /// That log is a plain file in the artefact directory (it is large,
    /// append-only and read with ordinary tools); a backend with no artefact
    /// directory drops the record.
    async fn append_io_event(&self, event: ProviderIoEvent) -> Result<(), CoreError>;
}

/// The set of sessions.
///
/// `project` is the grouping a session was created under (derived from the
/// directory it was started in). Lookups take a *hint* because a session
/// created for another project must still be found.
#[async_trait]
pub trait SessionBackend: Send + Sync {
    /// Creates the session (or re-opens an existing one, replacing its
    /// metadata and keeping everything else).
    async fn create(
        &self,
        project: &str,
        id: &str,
        metadata: &SessionMetadata,
    ) -> Result<Arc<dyn SessionStorage>, CoreError>;

    /// Creates a sub-session owned by `parent` (a delegation). It is not
    /// listed, cannot be found by id, and is deleted with its parent.
    async fn create_child(
        &self,
        parent: &dyn SessionStorage,
        id: &str,
        metadata: &SessionMetadata,
    ) -> Result<Arc<dyn SessionStorage>, CoreError>;

    /// Finds an existing session, trying `project_hint` first and then every
    /// project. Pure: a miss creates nothing.
    async fn lookup(
        &self,
        project_hint: &str,
        id: &str,
    ) -> Result<Option<Arc<dyn SessionStorage>>, CoreError>;

    /// One entry per session, for one project or (`None`) all of them.
    async fn list(&self, project: Option<&str>) -> Result<Vec<SessionListEntry>, CoreError>;

    /// Removes the session and its sub-sessions. `Ok(false)` if it did not exist.
    async fn delete(&self, project_hint: &str, id: &str) -> Result<bool, CoreError>;
}

/// Whether `s` is safe to use as one path component (a project name or a
/// session id): non-empty, no separator, not a relative-path token. Ids come
/// from clients, so every backend refuses the rest rather than trusting them.
pub fn is_safe_component(s: &str) -> bool {
    if s.is_empty() || s == "." || s == ".." || s.contains(['/', '\0']) {
        return false;
    }
    // A backslash is an ordinary file-name character on Unix (and has always
    // been accepted there); it only separates path components on Windows.
    !(cfg!(windows) && s.contains(['\\', ':']))
}

pub(crate) fn unsafe_component_error(kind: &str, value: &str) -> CoreError {
    CoreError::MemoryError(format!(
        "invalid {kind} {value:?}: must not be empty or contain path separators"
    ))
}

/// Builds a list entry from a session's already-loaded parts. Pure, so a
/// backend can gather the parts however is cheapest for it (the filesystem
/// does it in one blocking pass) and still agree with every other backend.
pub(crate) fn entry_from_parts(
    metadata: SessionMetadata,
    last_activity_at: Option<DateTime<Utc>>,
    loaded: &LoadedMessages,
) -> SessionListEntry {
    // The most recent *user* message, not just the last of any kind: the same
    // derivation `session/load` reports, so a list entry and a loaded session
    // agree.
    let last_user_message_at = loaded
        .messages
        .iter()
        .zip(loaded.times.iter())
        .rev()
        .find(|(m, _)| matches!(m, Message::User(_)))
        .map(|(_, ts)| *ts);
    SessionListEntry {
        metadata,
        last_activity_at,
        message_count: loaded.messages.len(),
        last_user_message_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components_with_separators_or_dot_tokens_are_unsafe() {
        for bad in ["", ".", "..", "a/b", "../x", "x\0y", "/abs"] {
            assert!(!is_safe_component(bad), "{bad:?} must be refused");
        }
        for good in ["20261003125008", "9", "-Users-me-src-drift", "a.b", "..a", "uuid-1234"] {
            assert!(is_safe_component(good), "{good:?} must be accepted");
        }
    }
}
