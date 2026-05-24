//! Drift Core - Loop Engine, Session Management, and Memory Manager
//!
//! Core components for the Drift AI Agent framework including the loop execution engine,
//! session management, and memory handling.

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod loop_engine;
pub mod memory;
pub mod persistence;
pub mod session;

pub use loop_engine::{
    ActiveLoop, LoopDefinition, LoopEngine, LoopLoader, LoopOutcome, LoopState, MemoryEntry,
    TerminationConfig,
};
pub use memory::{MemoryManager, StoredMemory};
pub use persistence::{SessionMetadata, SessionStatus, SessionStore, TrajectoryEvent};
pub use session::{Session, SessionManager};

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
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
pub struct SessionId(pub String);

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct LoopConfig {
    pub name: String,
    pub description: String,
    pub steps: Vec<String>,
}

#[allow(dead_code)]
pub struct LegacySessionManager {
    sessions: std::collections::HashMap<SessionId, LegacySessionData>,
}

#[allow(dead_code)]
pub struct LegacySessionData {
    pub id: SessionId,
    pub loop_config: LoopConfig,
    pub memory: LegacyMemory,
}

#[allow(dead_code)]
pub struct LegacyMemory {
    data: std::collections::HashMap<String, serde_json::Value>,
}

impl LegacyMemory {
    pub fn new() -> Self {
        Self {
            data: std::collections::HashMap::new(),
        }
    }

    pub fn set(&mut self, key: &str, value: serde_json::Value) {
        self.data.insert(key.to_string(), value);
    }

    pub fn get(&self, key: &str) -> Option<&serde_json::Value> {
        self.data.get(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_legacy_memory_set_get() {
        let mut memory = LegacyMemory::new();
        let value = serde_json::json!({"test": "data"});

        memory.set("test_key", value.clone());
        assert_eq!(memory.get("test_key"), Some(&value));
    }

    #[test]
    fn test_legacy_memory_get_nonexistent() {
        let memory = LegacyMemory::new();
        assert!(memory.get("nonexistent").is_none());
    }

    #[test]
    fn test_session_id_clone() {
        let id = SessionId("test-session".to_string());
        let cloned = id.clone();
        assert_eq!(id.0, cloned.0);
    }

    #[test]
    fn test_loop_config_deserialization() {
        let yaml = r#"
name: test_loop
description: A test loop
steps:
  - step1
  - step2
"#;
        let config: LoopConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.name, "test_loop");
        assert_eq!(config.description, "A test loop");
        assert_eq!(config.steps, vec!["step1", "step2"]);
    }
}
