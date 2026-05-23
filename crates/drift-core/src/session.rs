use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::info;
use uuid::Uuid;

use crate::loop_engine::LoopDefinition;
use crate::memory::MemoryManager;
use crate::{CoreError, SessionId};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub name: String,
    pub created_at: u64,
    pub loop_definition: Option<LoopDefinition>,
    #[serde(skip)]
    pub memory: MemoryManager,
}

impl Session {
    pub fn new(name: String) -> Self {
        let id = SessionId(Uuid::new_v4().to_string());
        let created_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        Self {
            id,
            name,
            created_at,
            loop_definition: None,
            memory: MemoryManager::new(),
        }
    }

    pub fn with_loop_definition(mut self, loop_def: LoopDefinition) -> Self {
        self.loop_definition = Some(loop_def);
        self
    }
}

pub struct SessionManager {
    sessions: Arc<RwLock<HashMap<SessionId, Session>>>,
}

impl SessionManager {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn create_session(&self, name: String) -> Session {
        let session = Session::new(name);
        let id = session.id.clone();
        info!("Creating session: {} ({})", session.name, id.0);

        let mut sessions = self.sessions.write().await;
        sessions.insert(id, session.clone());
        session
    }

    pub async fn create_session_with_loop(
        &self,
        name: String,
        loop_def: LoopDefinition,
    ) -> Session {
        let session = Session::new(name).with_loop_definition(loop_def);
        let id = session.id.clone();
        info!("Creating session with loop: {} ({})", session.name, id.0);

        let mut sessions = self.sessions.write().await;
        sessions.insert(id, session.clone());
        session
    }

    pub async fn get_session(&self, id: &SessionId) -> Result<Session, CoreError> {
        let sessions = self.sessions.read().await;
        sessions
            .get(id)
            .cloned()
            .ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))
    }

    pub async fn list_sessions(&self) -> Vec<Session> {
        let sessions = self.sessions.read().await;
        sessions.values().cloned().collect()
    }

    pub async fn delete_session(&self, id: &SessionId) -> Result<(), CoreError> {
        let mut sessions = self.sessions.write().await;
        sessions
            .remove(id)
            .map(|_| {
                info!("Deleted session: {}", id.0);
            })
            .ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))
    }

    pub async fn session_exists(&self, id: &SessionId) -> bool {
        let sessions = self.sessions.read().await;
        sessions.contains_key(id)
    }

    pub async fn update_session_memory(
        &self,
        id: &SessionId,
        content: String,
    ) -> Result<bool, CoreError> {
        let mut sessions = self.sessions.write().await;
        let session = sessions
            .get_mut(id)
            .ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;

        Ok(session.memory.append_content(content))
    }

    pub async fn get_session_memory(&self, id: &SessionId) -> Result<String, CoreError> {
        let sessions = self.sessions.read().await;
        let session = sessions
            .get(id)
            .ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;

        Ok(session.memory.as_system_prompt())
    }

    pub async fn session_count(&self) -> usize {
        let sessions = self.sessions.read().await;
        sessions.len()
    }
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for SessionManager {
    fn clone(&self) -> Self {
        Self {
            sessions: Arc::clone(&self.sessions),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_session_manager_new() {
        let manager = SessionManager::new();
        assert_eq!(manager.session_count().await, 0);
    }

    #[tokio::test]
    async fn test_create_session() {
        let manager = SessionManager::new();
        let session = manager.create_session("Test Session".to_string()).await;

        assert_eq!(session.name, "Test Session");
        assert!(!session.id.0.is_empty());
        assert!(session.created_at > 0);
        assert_eq!(manager.session_count().await, 1);
    }

    #[tokio::test]
    async fn test_create_session_with_loop() {
        let manager = SessionManager::new();
        let yaml = r#"
name: test_loop
description: test
goal: test
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        let loop_def = LoopDefinition::from_yaml(yaml).unwrap();

        let session = manager
            .create_session_with_loop("Test With Loop".to_string(), loop_def)
            .await;

        assert_eq!(session.name, "Test With Loop");
        assert!(session.loop_definition.is_some());
        assert_eq!(session.loop_definition.unwrap().name, "test_loop");
    }

    #[tokio::test]
    async fn test_get_session() {
        let manager = SessionManager::new();
        let created = manager.create_session("Get Test".to_string()).await;

        let retrieved = manager.get_session(&created.id).await.unwrap();
        assert_eq!(retrieved.id.0, created.id.0);
        assert_eq!(retrieved.name, "Get Test");
    }

    #[tokio::test]
    async fn test_get_session_not_found() {
        let manager = SessionManager::new();
        let fake_id = SessionId("nonexistent".to_string());

        let result = manager.get_session(&fake_id).await;
        assert!(matches!(result, Err(CoreError::SessionNotFound(_))));
    }

    #[tokio::test]
    async fn test_list_sessions() {
        let manager = SessionManager::new();
        manager.create_session("Session 1".to_string()).await;
        manager.create_session("Session 2".to_string()).await;

        let sessions = manager.list_sessions().await;
        assert_eq!(sessions.len(), 2);

        let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"Session 1"));
        assert!(names.contains(&"Session 2"));
    }

    #[tokio::test]
    async fn test_list_sessions_empty() {
        let manager = SessionManager::new();
        let sessions = manager.list_sessions().await;
        assert!(sessions.is_empty());
    }

    #[tokio::test]
    async fn test_delete_session() {
        let manager = SessionManager::new();
        let session = manager.create_session("To Delete".to_string()).await;

        assert_eq!(manager.session_count().await, 1);
        manager.delete_session(&session.id).await.unwrap();
        assert_eq!(manager.session_count().await, 0);

        let result = manager.get_session(&session.id).await;
        assert!(matches!(result, Err(CoreError::SessionNotFound(_))));
    }

    #[tokio::test]
    async fn test_delete_session_not_found() {
        let manager = SessionManager::new();
        let fake_id = SessionId("nonexistent".to_string());

        let result = manager.delete_session(&fake_id).await;
        assert!(matches!(result, Err(CoreError::SessionNotFound(_))));
    }

    #[tokio::test]
    async fn test_session_exists() {
        let manager = SessionManager::new();
        let session = manager.create_session("Exists Test".to_string()).await;
        let fake_id = SessionId("fake".to_string());

        assert!(manager.session_exists(&session.id).await);
        assert!(!manager.session_exists(&fake_id).await);
    }

    #[tokio::test]
    async fn test_update_session_memory() {
        let manager = SessionManager::new();
        let session = manager.create_session("Memory Test".to_string()).await;

        let result = manager
            .update_session_memory(&session.id, "memory content".to_string())
            .await;
        assert!(result.unwrap());

        let result = manager
            .update_session_memory(&session.id, "memory content".to_string())
            .await;
        assert!(!result.unwrap());
    }

    #[tokio::test]
    async fn test_update_session_memory_not_found() {
        let manager = SessionManager::new();
        let fake_id = SessionId("nonexistent".to_string());

        let result = manager
            .update_session_memory(&fake_id, "content".to_string())
            .await;
        assert!(matches!(result, Err(CoreError::SessionNotFound(_))));
    }

    #[tokio::test]
    async fn test_get_session_memory() {
        let manager = SessionManager::new();
        let session = manager.create_session("Memory Get Test".to_string()).await;

        manager
            .update_session_memory(&session.id, "First memory".to_string())
            .await
            .unwrap();

        let memory = manager.get_session_memory(&session.id).await.unwrap();
        assert!(memory.contains("First memory"));
    }

    #[tokio::test]
    async fn test_get_session_memory_not_found() {
        let manager = SessionManager::new();
        let fake_id = SessionId("nonexistent".to_string());

        let result = manager.get_session_memory(&fake_id).await;
        assert!(matches!(result, Err(CoreError::SessionNotFound(_))));
    }

    #[tokio::test]
    async fn test_session_manager_clone() {
        let manager = SessionManager::new();
        manager.create_session("Clone Test".to_string()).await;

        let cloned = manager.clone();
        assert_eq!(cloned.session_count().await, 1);
    }

    #[tokio::test]
    async fn test_session_manager_default() {
        let manager = SessionManager::default();
        assert_eq!(manager.session_count().await, 0);
    }

    #[test]
    fn test_session_new() {
        let session = Session::new("Manual Session".to_string());
        assert_eq!(session.name, "Manual Session");
        assert!(!session.id.0.is_empty());
        assert!(session.loop_definition.is_none());
    }

    #[test]
    fn test_session_with_loop_definition() {
        let yaml = r#"
name: test_loop
description: test
goal: test
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        let loop_def = LoopDefinition::from_yaml(yaml).unwrap();
        let session = Session::new("With Loop".to_string()).with_loop_definition(loop_def);

        assert!(session.loop_definition.is_some());
    }

    #[tokio::test]
    async fn test_session_count() {
        let manager = SessionManager::new();
        assert_eq!(manager.session_count().await, 0);

        manager.create_session("Session 1".to_string()).await;
        assert_eq!(manager.session_count().await, 1);

        manager.create_session("Session 2".to_string()).await;
        assert_eq!(manager.session_count().await, 2);
    }
}
