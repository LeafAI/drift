//! Drift Core - Loop Engine, Session Management, and Memory Manager
//!
//! Core components for the Drift AI Agent framework including the loop execution engine,
//! session management, and memory handling.

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod background_task;
pub mod compaction;
pub mod memory;
pub mod normalize;
pub mod observers;
pub mod permissions;
pub mod persistence;
pub mod plan;
pub mod session;
pub mod workflow;
pub mod workflow_validation;

pub use background_task::{BackgroundTaskInfo, BackgroundTaskStatus, ProgressHandle};
pub use memory::{MemoryEntry, MemoryManager};
pub use observers::{LoggingObserver, StepContext, StepObserver};
pub use permissions::{Permission, PermissionError, PermissionSet};
pub use persistence::{
    ExportFormat, ProviderIoEvent, SessionMetadata, SessionStatus, SessionStore, StoredMessage,
    TrajectoryEvent,
};
pub use plan::{PlanItem, PlanItemStatus, PlanOp};
pub use session::{NudgeCondition, NudgeConfig, Session, SessionManager, SessionTokenUsage};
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
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
pub struct SessionId(pub String);

#[derive(Debug, Clone)]
pub struct SessionContext {
    pub session_id: SessionId,
    pub session_dir: std::path::PathBuf,
    pub cwd: std::path::PathBuf,
}

impl SessionContext {
    /// Creates a dummy context for tests.
    pub fn test() -> Self {
        Self {
            session_id: SessionId("test-session".to_string()),
            session_dir: std::path::PathBuf::from("."),
            cwd: std::path::PathBuf::from("."),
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
