//! Drift Core - Loop Engine, Session Management, and Memory Manager
//!
//! Core components for the Drift AI Agent framework including the loop execution engine,
//! session management, and memory handling.

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod agent_link;
pub mod background_task;
pub mod compaction;
pub mod delegation;
pub mod history;
pub mod memory;
pub mod normalize;
pub mod observers;
pub mod permissions;
pub mod persistence;
pub mod plan;
pub mod policy;
pub mod project;
pub mod replay;
pub mod session;
mod session_env;
pub mod storage;
pub mod web_app;
pub mod web_gate;
pub mod workflow;
pub mod workflow_validation;

pub use background_task::{BackgroundTaskInfo, BackgroundTaskStatus, ProgressHandle};
pub use delegation::{DelegationInfo, DelegationQueue, DelegationQueuedMessage};
pub use history::{HistoryCursor, HistoryPage, HistoryRange, HistoryWindow};
pub use memory::{MemoryEntry, MemoryManager};
pub use observers::{LoggingObserver, StepContext, StepObserver};
pub use permissions::{Permission, PermissionError, PermissionSet};
pub use persistence::{
    ExportFormat, ProviderIoEvent, SessionListEntry, SessionMetadata, SessionStatus, SessionStore,
    StoredMessage, TrajectoryEvent, project_name_for_cwd,
};
pub use plan::{PlanItem, PlanItemStatus, PlanOp};
pub use policy::{PolicyError, PolicyFileError, WorkerPolicy};
pub use project::{
    CreateProjectInput, PROJECT_SCHEMA_VERSION, Project, ProjectError, ProjectStore,
    UpdateProjectInput,
};
pub use replay::ProviderReplay;
pub use session::SavedOwner;
pub use session::{
    LoadOutcome, NudgeCondition, NudgeConfig, RunningWork, SCHEDULE_WAKEUP_KIND, Session,
    SessionBrief, SessionManager, SessionTokenUsage, ToolCatalog,
};
pub use session_env::SessionEnv;
pub use storage::{FsBackend, LoadedMessages, SessionBackend, SessionStorage};
pub use workflow::{WorkflowDefinition, WorkflowEngine, WorkflowLoader, WorkflowSource};
pub use workflow_validation::validate_workflow;

#[derive(Error, Debug)]
pub enum CoreError {
    #[error("Loop execution failed: {0}")]
    LoopExecutionError(String),

    #[error("Session not found: {0}")]
    SessionNotFound(String),

    #[error("Session already exists: {0}")]
    SessionAlreadyExists(String),

    #[error("Memory operation failed: {0}")]
    MemoryError(String),

    #[error("YAML parsing error: {0}")]
    YamlError(#[from] serde_yaml::Error),

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("Loop not found: {0}")]
    LoopNotFound(String),

    #[error("ACP protocol error: {0}")]
    ProtocolError(#[from] agent_client_protocol::Error),

    #[error("AI SDK error: {0}")]
    AiSdkError(#[from] aisdk::Error),

    #[error("Invalid plan operation: {0}")]
    PlanError(String),

    #[error("message index {0} out of range")]
    MessageIndexOutOfRange(usize),

    /// The message a history cursor names is no longer in the session.
    #[error("history cursor not found")]
    HistoryCursorNotFound,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
pub struct SessionId(pub String);

#[derive(Clone)]
pub struct SessionContext {
    pub session_id: SessionId,
    pub session_dir: std::path::PathBuf,
    pub cwd: std::path::PathBuf,
    /// Access to the owning [`SessionManager`], for tools that need to
    /// mutate session state directly (e.g. the `agent` tool replacing the
    /// active system prompt). `None` in contexts where no session manager
    /// is available or relevant (tests, and any call site that predates
    /// this field) — tools needing it must handle that case explicitly
    /// rather than assuming it is always populated.
    pub session_manager: Option<SessionManager>,
    /// Optional resolved `PATH` override from `config.yaml`'s `path` setting,
    /// applied to spawned child processes (`shell_exec`, etc.) without mutating
    /// global process environment state.
    pub path_override: Option<std::ffi::OsString>,
}

impl SessionContext {
    /// The variables that processes started for this session get, from its client.
    pub fn env(&self) -> SessionEnv {
        self.session_manager.as_ref().map(|m| m.session_env(&self.session_id)).unwrap_or_default()
    }
}

// Manual `Debug`: `SessionManager` does not implement it (it holds live
// `RwLock`/background-task state that isn't meaningfully printable), so it
// is shown only as present/absent rather than deriving and losing `Debug`
// for the whole struct.
impl std::fmt::Debug for SessionContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionContext")
            .field("session_id", &self.session_id)
            .field("session_dir", &self.session_dir)
            .field("cwd", &self.cwd)
            .field("session_manager", &self.session_manager.is_some())
            .field("path_override", &self.path_override)
            .finish()
    }
}

impl SessionContext {
    /// Creates a dummy context for tests. `session_manager` is `None`;
    /// tests that need it should build a `SessionContext` by hand instead.
    pub fn test() -> Self {
        Self {
            session_id: SessionId("test-session".to_string()),
            session_dir: std::path::PathBuf::from("."),
            cwd: std::path::PathBuf::from("."),
            session_manager: None,
            path_override: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_id_clone() {
        let id = SessionId("test-session".to_string());
        let cloned = id.clone();
        assert_eq!(id.0, cloned.0);
    }
}
