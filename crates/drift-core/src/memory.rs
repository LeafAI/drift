use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::info;
use uuid::Uuid;

use crate::CoreError;

fn new_id() -> String {
    Uuid::new_v4().to_string()
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MemoryEntry {
    #[serde(default = "new_id")]
    pub id: String,
    pub content: String,
    pub timestamp: u64,
}

impl MemoryEntry {
    pub fn new(content: String) -> Self {
        let id = Uuid::new_v4().to_string();
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        Self { id, content, timestamp }
    }

    pub fn content_hash(&self) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        self.content.hash(&mut hasher);
        hasher.finish()
    }
}

#[derive(Debug, Clone)]
pub struct MemoryManager {
    memories: Vec<MemoryEntry>,
    seen_hashes: HashSet<u64>,
    storage_path: Option<PathBuf>,
}

impl MemoryManager {
    pub fn new() -> Self {
        Self { memories: Vec::new(), seen_hashes: HashSet::new(), storage_path: None }
    }

    pub fn with_storage(path: PathBuf) -> Self {
        Self { memories: Vec::new(), seen_hashes: HashSet::new(), storage_path: Some(path) }
    }

    /// Returns the configured storage path, if any.
    pub fn storage_path(&self) -> Option<&Path> {
        self.storage_path.as_deref()
    }

    pub fn append(&mut self, entry: MemoryEntry) -> bool {
        let hash = entry.content_hash();
        if self.seen_hashes.contains(&hash) {
            return false;
        }
        self.seen_hashes.insert(hash);
        self.memories.push(entry);
        true
    }

    pub fn append_content(&mut self, content: String) -> bool {
        let entry = MemoryEntry::new(content);
        self.append(entry)
    }

    pub fn get(&self, id: &str) -> Option<&MemoryEntry> {
        self.memories.iter().find(|e| e.id == id)
    }

    pub fn update(&mut self, id: &str, content: String) -> bool {
        if let Some(entry) = self.memories.iter_mut().find(|e| e.id == id) {
            let old_hash = entry.content_hash();
            self.seen_hashes.remove(&old_hash);

            entry.content = content;
            entry.timestamp =
                SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();

            let new_hash = entry.content_hash();
            self.seen_hashes.insert(new_hash);
            true
        } else {
            false
        }
    }

    pub fn delete(&mut self, id: &str) -> bool {
        if let Some(pos) = self.memories.iter().position(|e| e.id == id) {
            let entry = self.memories.remove(pos);
            let hash = entry.content_hash();
            self.seen_hashes.remove(&hash);
            true
        } else {
            false
        }
    }

    pub fn list(&self) -> &[MemoryEntry] {
        &self.memories
    }

    /// Returns true if the number of memories exceeds the given capacity.
    pub fn capacity_exceeded(&self, capacity: usize) -> bool {
        self.memories.len() > capacity
    }

    /// Returns a reference to the memory entry with the oldest timestamp.
    pub fn oldest_entry(&self) -> Option<&MemoryEntry> {
        self.memories.iter().min_by_key(|m| m.timestamp)
    }

    pub fn save(&self) -> Result<(), CoreError> {
        let path = self
            .storage_path
            .as_ref()
            .ok_or_else(|| CoreError::MemoryError("No storage path configured".to_string()))?;

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                CoreError::MemoryError(format!("Failed to create directory: {}", e))
            })?;
        }

        let yaml = serde_yaml::to_string(&self.memories)
            .map_err(|e| CoreError::MemoryError(format!("Failed to serialize memories: {}", e)))?;

        fs::write(path, yaml)
            .map_err(|e| CoreError::MemoryError(format!("Failed to write memories: {}", e)))?;

        info!("Saved {} memories to {:?}", self.memories.len(), path);
        Ok(())
    }

    pub fn load(&mut self) -> Result<(), CoreError> {
        let path = self
            .storage_path
            .clone()
            .ok_or_else(|| CoreError::MemoryError("No storage path configured".to_string()))?;

        if !path.exists() {
            return Ok(());
        }

        let content = fs::read_to_string(&path)
            .map_err(|e| CoreError::MemoryError(format!("Failed to read memories: {}", e)))?;

        let loaded_memories: Vec<MemoryEntry> =
            if content.trim_start().starts_with('-') || content.trim_start().starts_with("[]") {
                serde_yaml::from_str(&content).map_err(|e| {
                    CoreError::MemoryError(format!("Failed to deserialize memories: {}", e))
                })?
            } else {
                serde_json::from_str(&content).map_err(|e| {
                    CoreError::MemoryError(format!("Failed to deserialize memories: {}", e))
                })?
            };

        for entry in loaded_memories {
            self.append(entry);
        }

        info!("Loaded {} memories from {:?}", self.memories.len(), path);
        Ok(())
    }

    pub fn as_system_prompt(&self) -> String {
        if self.memories.is_empty() {
            return String::from("No previous memories.");
        }

        let mut prompt = String::from("Previous memories and context:\n\n");
        for (i, entry) in self.memories.iter().enumerate() {
            prompt.push_str(&format!("{}. {}\n", i + 1, entry.content));
        }
        prompt
    }

    pub fn len(&self) -> usize {
        self.memories.len()
    }

    pub fn is_empty(&self) -> bool {
        self.memories.is_empty()
    }

    pub fn clear(&mut self) {
        self.memories.clear();
        self.seen_hashes.clear();
    }

    pub fn contains(&self, content: &str) -> bool {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        content.hash(&mut hasher);
        let hash = hasher.finish();
        self.seen_hashes.contains(&hash)
    }
}

impl Default for MemoryManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_memory_manager_new() {
        let manager = MemoryManager::new();
        assert!(manager.is_empty());
        assert_eq!(manager.len(), 0);
    }

    #[test]
    fn test_memory_entry_has_id() {
        let entry = MemoryEntry::new("test".to_string());
        assert!(!entry.id.is_empty());
        assert!(Uuid::parse_str(&entry.id).is_ok());
    }

    #[test]
    fn test_memory_entry_ids_are_unique() {
        let e1 = MemoryEntry::new("a".to_string());
        let e2 = MemoryEntry::new("a".to_string());
        assert_ne!(e1.id, e2.id);
    }

    #[test]
    fn test_memory_manager_append() {
        let mut manager = MemoryManager::new();
        let entry = MemoryEntry::new("test memory".to_string());

        assert!(manager.append(entry));
        assert_eq!(manager.len(), 1);
        assert!(!manager.is_empty());
    }

    #[test]
    fn test_memory_manager_append_content() {
        let mut manager = MemoryManager::new();

        assert!(manager.append_content("memory 1".to_string()));
        assert!(manager.append_content("memory 2".to_string()));
        assert_eq!(manager.len(), 2);
    }

    #[test]
    fn test_memory_manager_deduplication() {
        let mut manager = MemoryManager::new();

        assert!(manager.append_content("same content".to_string()));
        assert!(!manager.append_content("same content".to_string()));
        assert_eq!(manager.len(), 1);
    }

    #[test]
    fn test_memory_manager_deduplication_different_timestamps() {
        let mut manager = MemoryManager::new();
        let entry1 = MemoryEntry::new("same content".to_string());
        let entry2 = MemoryEntry::new("same content".to_string());

        assert!(manager.append(entry1));
        assert!(!manager.append(entry2));
        assert_eq!(manager.len(), 1);
    }

    #[test]
    fn test_memory_manager_contains() {
        let mut manager = MemoryManager::new();
        manager.append_content("test content".to_string());

        assert!(manager.contains("test content"));
        assert!(!manager.contains("other content"));
    }

    #[test]
    fn test_memory_manager_as_system_prompt_empty() {
        let manager = MemoryManager::new();
        assert_eq!(manager.as_system_prompt(), "No previous memories.");
    }

    #[test]
    fn test_memory_manager_as_system_prompt_with_content() {
        let mut manager = MemoryManager::new();
        manager.append_content("First memory".to_string());
        manager.append_content("Second memory".to_string());

        let prompt = manager.as_system_prompt();
        assert!(prompt.contains("Previous memories"));
        assert!(prompt.contains("First memory"));
        assert!(prompt.contains("Second memory"));
        assert!(prompt.contains("1."));
        assert!(prompt.contains("2."));
    }

    #[test]
    fn test_memory_manager_clear() {
        let mut manager = MemoryManager::new();
        manager.append_content("memory 1".to_string());
        manager.append_content("memory 2".to_string());

        assert_eq!(manager.len(), 2);
        manager.clear();
        assert_eq!(manager.len(), 0);
        assert!(manager.is_empty());
    }

    #[test]
    fn test_memory_manager_save_and_load_yaml() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("memories.yaml");

        let mut manager = MemoryManager::with_storage(path.clone());
        manager.append_content("saved memory 1".to_string());
        manager.append_content("saved memory 2".to_string());

        manager.save().unwrap();
        assert!(path.exists());

        let mut loaded_manager = MemoryManager::with_storage(path);
        loaded_manager.load().unwrap();

        assert_eq!(loaded_manager.len(), 2);
        assert!(loaded_manager.contains("saved memory 1"));
        assert!(loaded_manager.contains("saved memory 2"));
    }

    #[test]
    fn test_memory_manager_load_nonexistent() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nonexistent.yaml");

        let mut manager = MemoryManager::with_storage(path);
        let result = manager.load();
        assert!(result.is_ok());
        assert!(manager.is_empty());
    }

    #[test]
    fn test_memory_manager_save_without_path() {
        let manager = MemoryManager::new();
        let result = manager.save();
        assert!(matches!(result, Err(CoreError::MemoryError(_))));
    }

    #[test]
    fn test_memory_manager_load_without_path() {
        let mut manager = MemoryManager::new();
        let result = manager.load();
        assert!(matches!(result, Err(CoreError::MemoryError(_))));
    }

    #[test]
    fn test_memory_manager_default() {
        let manager = MemoryManager::default();
        assert!(manager.is_empty());
    }

    #[test]
    fn test_memory_manager_with_storage() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.yaml");
        let manager = MemoryManager::with_storage(path);
        assert!(manager.storage_path.is_some());
        assert!(manager.is_empty());
    }

    #[test]
    fn test_memory_manager_deduplication_after_load() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("memories.yaml");

        let mut manager1 = MemoryManager::with_storage(path.clone());
        manager1.append_content("duplicate test".to_string());
        manager1.save().unwrap();

        let mut manager2 = MemoryManager::with_storage(path);
        manager2.load().unwrap();

        assert!(!manager2.append_content("duplicate test".to_string()));
        assert_eq!(manager2.len(), 1);
    }

    #[test]
    fn test_memory_manager_get_by_id() {
        let mut manager = MemoryManager::new();
        manager.append_content("test content".to_string());

        let all = manager.list();
        let id = all[0].id.clone();

        let entry = manager.get(&id);
        assert!(entry.is_some());
        assert_eq!(entry.unwrap().content, "test content");
    }

    #[test]
    fn test_memory_manager_get_nonexistent_id() {
        let manager = MemoryManager::new();
        assert!(manager.get("nonexistent-id").is_none());
    }

    #[test]
    fn test_memory_manager_update() {
        let mut manager = MemoryManager::new();
        manager.append_content("original content".to_string());

        let id = manager.list()[0].id.clone();
        assert!(manager.update(&id, "updated content".to_string()));

        let entry = manager.get(&id).unwrap();
        assert_eq!(entry.content, "updated content");
    }

    #[test]
    fn test_memory_manager_update_nonexistent() {
        let mut manager = MemoryManager::new();
        assert!(!manager.update("nonexistent", "new content".to_string()));
    }

    #[test]
    fn test_memory_manager_delete() {
        let mut manager = MemoryManager::new();
        manager.append_content("to be deleted".to_string());

        let id = manager.list()[0].id.clone();
        assert!(manager.delete(&id));
        assert!(manager.is_empty());
    }

    #[test]
    fn test_memory_manager_delete_nonexistent() {
        let mut manager = MemoryManager::new();
        assert!(!manager.delete("nonexistent"));
    }

    #[test]
    fn test_memory_manager_list() {
        let mut manager = MemoryManager::new();
        manager.append_content("memory 1".to_string());
        manager.append_content("memory 2".to_string());

        let list = manager.list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].content, "memory 1");
        assert_eq!(list[1].content, "memory 2");
    }

    #[test]
    fn test_memory_manager_update_deduplication() {
        let mut manager = MemoryManager::new();
        manager.append_content("content A".to_string());
        manager.append_content("content B".to_string());

        let id = manager.list()[0].id.clone();
        manager.update(&id, "content B".to_string());

        assert!(manager.contains("content B"));
    }

    #[test]
    fn test_memory_manager_save_creates_parent_dirs() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested").join("deep").join("memories.yaml");

        let mut manager = MemoryManager::with_storage(path.clone());
        manager.append_content("test".to_string());
        manager.save().unwrap();

        assert!(path.exists());
    }

    #[test]
    fn test_memory_manager_load_legacy_json() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("memories.json");

        let json = r#"[{"content":"legacy memory","timestamp":1234567890}]"#;
        fs::write(&path, json).unwrap();

        let mut manager = MemoryManager::with_storage(path);
        manager.load().unwrap();

        assert_eq!(manager.len(), 1);
        assert!(manager.contains("legacy memory"));
    }

    #[test]
    fn test_memory_manager_save_load_roundtrip_preserves_ids() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("memories.yaml");

        let mut manager = MemoryManager::with_storage(path.clone());
        manager.append_content("test".to_string());
        let original_id = manager.list()[0].id.clone();

        manager.save().unwrap();

        let mut loaded = MemoryManager::with_storage(path);
        loaded.load().unwrap();

        let loaded_id = loaded.list()[0].id.clone();
        assert_eq!(original_id, loaded_id);
    }

    #[test]
    fn test_capacity_exceeded() {
        let mut manager = MemoryManager::new();
        // Empty: 0 < 5, capacity not exceeded
        assert!(!manager.capacity_exceeded(5));
        // Exactly at capacity: 5 == 5, not exceeded
        for i in 0..5 {
            manager.append_content(format!("memory {i}"));
        }
        assert!(!manager.capacity_exceeded(5));
        // One over: 6 > 5, exceeded
        manager.append_content("overflow".to_string());
        assert!(manager.capacity_exceeded(5));
    }

    #[test]
    fn test_oldest_entry() {
        let mut manager = MemoryManager::new();
        assert!(manager.oldest_entry().is_none());

        // Create entries with manually set timestamps to control ordering
        let mut entry1 = MemoryEntry::new("oldest".to_string());
        entry1.timestamp = 100;
        let mut entry2 = MemoryEntry::new("newest".to_string());
        entry2.timestamp = 200;
        let mut entry3 = MemoryEntry::new("middle".to_string());
        entry3.timestamp = 150;

        manager.append(entry1);
        manager.append(entry2);
        manager.append(entry3);

        let oldest = manager.oldest_entry().unwrap();
        assert_eq!(oldest.content, "oldest");
        assert_eq!(oldest.timestamp, 100);
    }
}
