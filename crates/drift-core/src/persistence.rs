//! Session persistence layer for the Drift AI agent framework.
//!
//! Stores session metadata and trajectory events under `~/.drift/sessions/`
//! following a pattern similar to Claude Code's project session management.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tracing::info;

use crate::CoreError;

/// Metadata for a single session, stored as `metadata.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMetadata {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub model: Option<String>,
    pub status: SessionStatus,
    pub project_name: String,
}

/// The lifecycle status of a session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum SessionStatus {
    Active,
    Completed,
    Failed,
}

/// A single event in the session trajectory, written as one JSON line in `trajectory.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum TrajectoryEvent {
    #[serde(rename = "user")]
    User {
        timestamp: String,
        content: String,
    },
    #[serde(rename = "assistant")]
    Assistant {
        timestamp: String,
        content: String,
    },
    #[serde(rename = "tool_use")]
    ToolUse {
        timestamp: String,
        tool_name: String,
        arguments: serde_json::Value,
        tool_call_id: Option<String>,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        timestamp: String,
        tool_name: String,
        content: serde_json::Value,
        is_error: bool,
        tool_call_id: Option<String>,
    },
}

/// Manages on-disk persistence for a single session under `~/.drift/sessions/<project>/<session>/`.
#[derive(Debug, Clone)]
pub struct SessionStore {
    session_dir: PathBuf,
    trajectory_path: PathBuf,
    metadata_path: PathBuf,
}

impl SessionStore {
    /// Creates (or opens) the directory for a session and writes initial metadata.
    pub fn new(
        base_dir: &Path,
        project_name: &str,
        session_id: &str,
    ) -> Result<Self, CoreError> {
        let session_dir = base_dir
            .join("sessions")
            .join(project_name)
            .join(session_id);
        let trajectory_path = session_dir.join("trajectory.jsonl");
        let metadata_path = session_dir.join("metadata.json");

        fs::create_dir_all(&session_dir).map_err(|e| {
            CoreError::MemoryError(format!("Failed to create session dir {:?}: {}", session_dir, e))
        })?;

        info!("Session directory: {:?}", session_dir);

        Ok(Self {
            session_dir,
            trajectory_path,
            metadata_path,
        })
    }

    /// Initializes the session by writing metadata. Idempotent — overwrites existing.
    pub fn init_metadata(&self, metadata: &SessionMetadata) -> Result<(), CoreError> {
        self.write_metadata(metadata)
    }

    /// Writes (overwrites) `metadata.json`.
    pub fn write_metadata(&self, metadata: &SessionMetadata) -> Result<(), CoreError> {
        let json = serde_json::to_string_pretty(metadata).map_err(|e| {
            CoreError::MemoryError(format!("Failed to serialize metadata: {}", e))
        })?;
        fs::write(&self.metadata_path, json).map_err(|e| {
            CoreError::MemoryError(format!("Failed to write metadata: {}", e))
        })?;
        Ok(())
    }

    /// Reads `metadata.json`.
    pub fn load_metadata(&self) -> Result<SessionMetadata, CoreError> {
        let content = fs::read_to_string(&self.metadata_path).map_err(|e| {
            CoreError::MemoryError(format!("Failed to read metadata: {}", e))
        })?;
        serde_json::from_str(&content).map_err(|e| {
            CoreError::MemoryError(format!("Failed to deserialize metadata: {}", e))
        })
    }

    /// Appends a single trajectory event as a JSON line to `trajectory.jsonl`.
    pub fn append_event(&self, event: &TrajectoryEvent) -> Result<(), CoreError> {
        let line =
            serde_json::to_string(event).map_err(|e| {
                CoreError::MemoryError(format!("Failed to serialize event: {}", e))
            })?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.trajectory_path)
            .map_err(|e| {
                CoreError::MemoryError(format!(
                    "Failed to open trajectory file {:?}: {}",
                    self.trajectory_path, e
                ))
            })?;
        writeln!(file, "{}", line).map_err(|e| {
            CoreError::MemoryError(format!("Failed to write trajectory event: {}", e))
        })?;
        Ok(())
    }

    /// Reads all events from `trajectory.jsonl`. Returns an empty Vec if the file does not exist.
    pub fn load_trajectory(&self) -> Result<Vec<TrajectoryEvent>, CoreError> {
        if !self.trajectory_path.exists() {
            return Ok(Vec::new());
        }
        let content = fs::read_to_string(&self.trajectory_path).map_err(|e| {
            CoreError::MemoryError(format!("Failed to read trajectory: {}", e))
        })?;
        let mut events = Vec::new();
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let event: TrajectoryEvent = serde_json::from_str(line).map_err(|e| {
                CoreError::MemoryError(format!("Failed to deserialize trajectory event: {}", e))
            })?;
            events.push(event);
        }
        Ok(events)
    }

    /// Lists all session IDs for a given project directory.
    pub fn list_sessions(
        base_dir: &Path,
        project_name: &str,
    ) -> Result<Vec<String>, CoreError> {
        let project_dir = base_dir.join("sessions").join(project_name);
        if !project_dir.exists() {
            return Ok(Vec::new());
        }
        let mut sessions = Vec::new();
        let entries = fs::read_dir(&project_dir).map_err(|e| {
            CoreError::MemoryError(format!("Failed to read project dir {:?}: {}", project_dir, e))
        })?;
        for entry in entries {
            let entry = entry.map_err(|e| {
                CoreError::MemoryError(format!("Failed to read dir entry: {}", e))
            })?;
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                if let Some(name) = entry.file_name().to_str() {
                    sessions.push(name.to_string());
                }
            }
        }
        Ok(sessions)
    }

    /// Returns the session directory path.
    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn make_store(dir: &Path) -> SessionStore {
        SessionStore::new(dir, "test-project", "session-1").unwrap()
    }

    fn make_metadata() -> SessionMetadata {
        SessionMetadata {
            id: "session-1".to_string(),
            name: "Test Session".to_string(),
            created_at: "2026-05-23T10:00:00Z".to_string(),
            model: Some("gpt-4o".to_string()),
            status: SessionStatus::Active,
            project_name: "test-project".to_string(),
        }
    }

    #[test]
    fn test_session_store_creates_directory_structure() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        assert!(store.session_dir().exists());
        assert!(store.session_dir().join("trajectory.jsonl").parent().is_some());
    }

    #[test]
    fn test_write_and_load_metadata() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        let metadata = make_metadata();

        store.write_metadata(&metadata).unwrap();
        let loaded = store.load_metadata().unwrap();

        assert_eq!(loaded.id, "session-1");
        assert_eq!(loaded.name, "Test Session");
        assert_eq!(loaded.status, SessionStatus::Active);
        assert_eq!(loaded.model, Some("gpt-4o".to_string()));
    }

    #[test]
    fn test_init_metadata_idempotent() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());

        let m1 = make_metadata();
        store.init_metadata(&m1).unwrap();

        let m2 = SessionMetadata {
            name: "Updated".to_string(),
            status: SessionStatus::Completed,
            ..m1.clone()
        };
        store.init_metadata(&m2).unwrap();

        let loaded = store.load_metadata().unwrap();
        assert_eq!(loaded.name, "Updated");
        assert_eq!(loaded.status, SessionStatus::Completed);
    }

    #[test]
    fn test_append_and_load_trajectory() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());

        store
            .append_event(&TrajectoryEvent::User {
                timestamp: "2026-05-23T10:00:00Z".to_string(),
                content: "Hello".to_string(),
            })
            .unwrap();
        store
            .append_event(&TrajectoryEvent::Assistant {
                timestamp: "2026-05-23T10:00:01Z".to_string(),
                content: "Hi there!".to_string(),
            })
            .unwrap();

        let events = store.load_trajectory().unwrap();
        assert_eq!(events.len(), 2);

        match &events[0] {
            TrajectoryEvent::User { content, .. } => assert_eq!(content, "Hello"),
            _ => panic!("Expected User event"),
        }
        match &events[1] {
            TrajectoryEvent::Assistant { content, .. } => assert_eq!(content, "Hi there!"),
            _ => panic!("Expected Assistant event"),
        }
    }

    #[test]
    fn test_append_tool_use_and_result() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());

        store
            .append_event(&TrajectoryEvent::ToolUse {
                timestamp: "2026-05-23T10:00:02Z".to_string(),
                tool_name: "file/read".to_string(),
                arguments: serde_json::json!({ "path": "/tmp/test.txt" }),
                tool_call_id: Some("call-1".to_string()),
            })
            .unwrap();
        store
            .append_event(&TrajectoryEvent::ToolResult {
                timestamp: "2026-05-23T10:00:03Z".to_string(),
                tool_name: "file/read".to_string(),
                content: serde_json::json!({ "content": "file contents" }),
                is_error: false,
                tool_call_id: Some("call-1".to_string()),
            })
            .unwrap();

        let events = store.load_trajectory().unwrap();
        assert_eq!(events.len(), 2);

        match &events[0] {
            TrajectoryEvent::ToolUse {
                tool_name,
                tool_call_id,
                ..
            } => {
                assert_eq!(tool_name, "file/read");
                assert_eq!(tool_call_id.as_deref(), Some("call-1"));
            }
            _ => panic!("Expected ToolUse event"),
        }
        match &events[1] {
            TrajectoryEvent::ToolResult { is_error, .. } => {
                assert!(!is_error);
            }
            _ => panic!("Expected ToolResult event"),
        }
    }

    #[test]
    fn test_load_trajectory_nonexistent_file() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        // Don't write anything — file doesn't exist
        let events = store.load_trajectory().unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn test_load_trajectory_empty_file() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        // Create empty file
        fs::write(store.trajectory_path.as_path(), "").unwrap();
        let events = store.load_trajectory().unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn test_list_sessions_empty() {
        let dir = tempdir().unwrap();
        let sessions = SessionStore::list_sessions(dir.path(), "empty-project").unwrap();
        assert!(sessions.is_empty());
    }

    #[test]
    fn test_list_sessions_with_sessions() {
        let dir = tempdir().unwrap();
        SessionStore::new(dir.path(), "multi-project", "session-a").unwrap();
        SessionStore::new(dir.path(), "multi-project", "session-b").unwrap();

        let mut sessions = SessionStore::list_sessions(dir.path(), "multi-project").unwrap();
        sessions.sort();
        assert_eq!(sessions, vec!["session-a", "session-b"]);
    }

    #[test]
    fn test_load_metadata_not_found() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        // Remove metadata file that was created by new()
        fs::remove_file(&store.metadata_path).unwrap();
        // Don't write metadata
        let result = store.load_metadata();
        assert!(result.is_err());
    }

    #[test]
    fn test_trajectory_event_serialization_roundtrip() {
        let event = TrajectoryEvent::User {
            timestamp: "2026-05-23T10:00:00Z".to_string(),
            content: "Hello\nWorld".to_string(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: TrajectoryEvent = serde_json::from_str(&json).unwrap();
        match parsed {
            TrajectoryEvent::User { content, .. } => assert_eq!(content, "Hello\nWorld"),
            _ => panic!("Expected User event"),
        }
    }
}
