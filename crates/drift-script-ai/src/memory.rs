//! Memory binding for Drift Script — 4-scope memory hierarchy.
//!
//! | Scope   | Path                                                    | Writable |
//! |---------|---------------------------------------------------------|----------|
//! | global  | /etc/drift/memories.yaml                                | read-only |
//! | user    | ~/.drift/memories.yaml                                  | yes |
//! | project | ~/.drift/sessions/<project>/memories.yaml               | yes |
//! | session | ~/.drift/sessions/<project>/<session_id>/memories.yaml  | yes |
//!
//! Provides script access via `memory.global`, `memory.user`, `memory.project`,
//! and `memory.session` objects, each exposing `add`, `list`, `get`, `update`,
//! `delete`. Global scope is read-only — write operations are rejected.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use drift_core::{MemoryEntry, MemoryManager};
use drift_script::value::{DriftValue, NativeFn};
use drift_script::{BindingProvider, Environment};
use tokio::sync::Mutex;

/// 4-scope memory binding provider.
#[derive(Clone)]
pub struct MemoryBinding {
    global_manager: Arc<Mutex<MemoryManager>>,
    user_manager: Arc<Mutex<MemoryManager>>,
    project_manager: Arc<Mutex<MemoryManager>>,
    session_manager: Arc<Mutex<MemoryManager>>,
}

impl MemoryBinding {
    /// Creates a new 4-scope MemoryBinding for the given working directory.
    ///
    /// Global scope is read-only and loaded from `/etc/drift/memories.yaml`.
    /// User scope is loaded from `~/.drift/memories.yaml`.
    /// Project scope is loaded from `~/.drift/sessions/<project>/memories.yaml`
    /// (with lazy fallback to the old `~/.drift/projects/<sanitized>/memories.yaml`).
    /// Session scope is created with an empty path — call [`new_session`] to set it.
    pub fn new(cwd: &Path) -> Option<Self> {
        let home = dirs::home_dir()?;
        let global_path = PathBuf::from("/etc/drift/memories.yaml");
        let user_path = home.join(".drift").join("memories.yaml");
        let project_path = resolve_project_memory_path(cwd, &home);

        Some(Self {
            global_manager: Arc::new(Mutex::new(MemoryManager::with_storage(global_path))),
            user_manager: Arc::new(Mutex::new(MemoryManager::with_storage(user_path))),
            project_manager: Arc::new(Mutex::new(MemoryManager::with_storage(project_path))),
            session_manager: Arc::new(Mutex::new(MemoryManager::new())),
        })
    }

    /// Returns an empty MemoryBinding with no storage paths (for fallback).
    pub fn empty() -> Self {
        Self {
            global_manager: Arc::new(Mutex::new(MemoryManager::new())),
            user_manager: Arc::new(Mutex::new(MemoryManager::new())),
            project_manager: Arc::new(Mutex::new(MemoryManager::new())),
            session_manager: Arc::new(Mutex::new(MemoryManager::new())),
        }
    }

    /// Creates a MemoryBinding with explicit managers (for testing).
    pub fn with_managers(
        global: Arc<Mutex<MemoryManager>>,
        user: Arc<Mutex<MemoryManager>>,
        project: Arc<Mutex<MemoryManager>>,
        session: Arc<Mutex<MemoryManager>>,
    ) -> Self {
        Self {
            global_manager: global,
            user_manager: user,
            project_manager: project,
            session_manager: session,
        }
    }

    /// Returns the global memory manager.
    pub fn global_manager(&self) -> Arc<Mutex<MemoryManager>> {
        Arc::clone(&self.global_manager)
    }

    /// Returns the user memory manager.
    pub fn user_manager(&self) -> Arc<Mutex<MemoryManager>> {
        Arc::clone(&self.user_manager)
    }

    /// Returns the project memory manager.
    pub fn project_manager(&self) -> Arc<Mutex<MemoryManager>> {
        Arc::clone(&self.project_manager)
    }

    /// Returns the session memory manager.
    pub fn session_manager(&self) -> Arc<Mutex<MemoryManager>> {
        Arc::clone(&self.session_manager)
    }

    /// Resolves a scope name to its manager.
    pub fn scope_manager(&self, scope: &str) -> Result<Arc<Mutex<MemoryManager>>, String> {
        match scope {
            "global" => Ok(Arc::clone(&self.global_manager)),
            "user" => Ok(Arc::clone(&self.user_manager)),
            "project" => Ok(Arc::clone(&self.project_manager)),
            "session" => Ok(Arc::clone(&self.session_manager)),
            _ => Err(format!("unknown scope: {}", scope)),
        }
    }

    /// Sets up session-scoped memory for the given session id. Idempotent and
    /// safe to call on every `session/prompt` turn (not just once at session
    /// creation): a call for a session whose path is already configured is a
    /// no-op, so in-memory entries added via `memory_add(scope: "session")`
    /// earlier in the same session are never discarded by a later call.
    ///
    /// The first call for a given session replaces the (path-less) manager
    /// and loads any entries already persisted for it from disk -- so this
    /// is also safe to call after a session has been restored across a
    /// process restart, picking up its prior session-scope memories rather
    /// than starting that scope over.
    pub async fn new_session(&self, cwd: &Path, session_id: &str) {
        let home = match dirs::home_dir() {
            Some(h) => h,
            None => return,
        };
        let project = derive_project_name(cwd);
        let path = home
            .join(".drift")
            .join("sessions")
            .join(&project)
            .join(session_id)
            .join("memories.yaml");

        let mut mgr = self.session_manager.lock().await;
        if mgr.storage_path() == Some(path.as_path()) {
            return;
        }
        let mut fresh = MemoryManager::with_storage(path);
        if let Err(e) = fresh.load() {
            tracing::warn!(
                "Failed to load session-scope memories for session {}: {}",
                session_id,
                e
            );
        }
        *mgr = fresh;
    }

    /// Loads all four managers from disk. Silently succeeds if a file
    /// doesn't exist (empty scope).
    pub async fn load(&self) -> Result<(), drift_core::CoreError> {
        for mgr in
            [&self.global_manager, &self.user_manager, &self.project_manager, &self.session_manager]
        {
            let mut m = mgr.lock().await;
            m.load()?;
        }
        Ok(())
    }

    /// Saves all four managers to disk.
    pub async fn save(&self) -> Result<(), drift_core::CoreError> {
        for mgr in
            [&self.global_manager, &self.user_manager, &self.project_manager, &self.session_manager]
        {
            let m = mgr.lock().await;
            m.save()?;
        }
        Ok(())
    }

    /// Atomically promotes a memory from its source scope to a target scope.
    ///
    /// Copies content to the target scope (with dedup), then deletes from the
    /// source. Both scopes are saved. Returns an error if the source memory is
    /// not found, the target already has duplicate content, or the scope name
    /// is invalid.
    pub async fn promote(
        &self,
        source_scope: &str,
        id: &str,
        target_scope: &str,
    ) -> Result<(), String> {
        let source = self.scope_manager(source_scope)?;
        let target = self.scope_manager(target_scope)?;

        let content = {
            let src = source.lock().await;
            let entry =
                src.get(id).ok_or_else(|| "memory not found in source scope".to_string())?;
            entry.content.clone()
        };

        {
            let mut tgt = target.lock().await;
            if !tgt.append_content(content) {
                return Err("duplicate content in target scope".to_string());
            }
            tgt.save().map_err(|e| format!("failed to save target: {}", e))?;
        }

        {
            let mut src = source.lock().await;
            src.delete(id);
            src.save().map_err(|e| format!("failed to save source: {}", e))?;
        }

        Ok(())
    }

    /// Builds a layered system-prompt section from all 4 scopes.
    ///
    /// Scopes are traversed from most-specific (session) to least-specific
    /// (global), with content-hash deduplication across scopes. Empty scopes
    /// are omitted. Returns an empty string if there are no memories at all.
    pub async fn as_layered_prompt(&self) -> String {
        use std::collections::HashSet;
        let mut seen: HashSet<String> = HashSet::new();
        let mut parts: Vec<String> = Vec::new();

        for (label, mgr) in [
            ("Session", &self.session_manager),
            ("Project", &self.project_manager),
            ("User", &self.user_manager),
            ("Global", &self.global_manager),
        ] {
            let m = mgr.lock().await;
            let entries = m.list();
            let unique: Vec<&MemoryEntry> =
                entries.iter().filter(|e| seen.insert(e.content.clone())).collect();
            if !unique.is_empty() {
                let mut section = format!("### {}\n", label);
                for entry in unique {
                    section.push_str(&format!("- {}\n", entry.content));
                }
                parts.push(section);
            }
        }

        if parts.is_empty() {
            String::new()
        } else {
            format!("## Memories\n\n{}", parts.join("\n"))
        }
    }
}

/// Derives the project name from cwd by replacing `/` with `-`, matching
/// the session storage layout (`~/.drift/sessions/<project>/`).
fn derive_project_name(cwd: &Path) -> String {
    cwd.to_string_lossy().replace('/', "-")
}

/// Resolves the project memory path, with lazy fallback to the old location.
///
/// The canonical location is `~/.drift/sessions/<project>/memories.yaml`. If
/// that path doesn't exist but the old `~/.drift/projects/<sanitized>/memories.yaml`
/// does, fall back to the old path so existing memories aren't lost. First
/// write through the new manager will save to the canonical path.
fn resolve_project_memory_path(cwd: &Path, home: &Path) -> PathBuf {
    let project = derive_project_name(cwd);
    let new_path = home.join(".drift").join("sessions").join(&project).join("memories.yaml");

    if new_path.exists() {
        return new_path;
    }

    let sanitized = cwd.to_string_lossy().trim_start_matches('/').replace('/', "-");
    let old_path = home.join(".drift").join("projects").join(&sanitized).join("memories.yaml");

    if old_path.exists() { old_path } else { new_path }
}

fn create_memory_object(
    manager: Arc<Mutex<MemoryManager>>,
    is_readonly: bool,
) -> HashMap<String, DriftValue> {
    let mut obj = HashMap::new();

    // Read-only scopes (global) reject write operations.
    if is_readonly {
        let read_only_fn: NativeFn = Arc::new(move |_args| {
            Box::pin(async move { make_error("global memory is read-only") })
        });
        obj.insert("add".to_string(), DriftValue::NativeFunction(read_only_fn.clone()));
        obj.insert("update".to_string(), DriftValue::NativeFunction(read_only_fn.clone()));
        obj.insert("delete".to_string(), DriftValue::NativeFunction(read_only_fn.clone()));
    } else {
        let mgr = Arc::clone(&manager);
        let add_fn: NativeFn = Arc::new(move |args| {
            let mgr = Arc::clone(&mgr);
            Box::pin(async move {
                let content = match args.first() {
                    Some(DriftValue::String(s)) => s.as_ref().clone(),
                    _ => return make_error("memory.add: content string is required"),
                };

                let mut mgr = mgr.lock().await;
                let entry = MemoryEntry::new(content);
                let id = entry.id.clone();
                mgr.append(entry);

                if let Err(e) = mgr.save() {
                    return make_error(&format!("Failed to save: {}", e));
                }

                let mut result = HashMap::new();
                result.insert("success".to_string(), DriftValue::Bool(true));
                result.insert("id".to_string(), DriftValue::String(Arc::new(id)));
                DriftValue::Object(result)
            })
        });
        obj.insert("add".to_string(), DriftValue::NativeFunction(add_fn));

        let mgr = Arc::clone(&manager);
        let update_fn: NativeFn = Arc::new(move |args| {
            let mgr = Arc::clone(&mgr);
            Box::pin(async move {
                let id = match args.first() {
                    Some(DriftValue::String(s)) => s.as_ref().clone(),
                    _ => return make_error("memory.update: id string is required"),
                };
                let content = match args.get(1) {
                    Some(DriftValue::String(s)) => s.as_ref().clone(),
                    _ => return make_error("memory.update: content string is required"),
                };

                let mut mgr = mgr.lock().await;
                if !mgr.update(&id, content) {
                    return make_error(&format!("Memory '{}' not found", id));
                }

                if let Err(e) = mgr.save() {
                    return make_error(&format!("Failed to save: {}", e));
                }

                let mut result = HashMap::new();
                result.insert("success".to_string(), DriftValue::Bool(true));
                DriftValue::Object(result)
            })
        });
        obj.insert("update".to_string(), DriftValue::NativeFunction(update_fn));

        let mgr = Arc::clone(&manager);
        let delete_fn: NativeFn = Arc::new(move |args| {
            let mgr = Arc::clone(&mgr);
            Box::pin(async move {
                let id = match args.first() {
                    Some(DriftValue::String(s)) => s.as_ref().clone(),
                    _ => return make_error("memory.delete: id string is required"),
                };

                let mut mgr = mgr.lock().await;
                if !mgr.delete(&id) {
                    return make_error(&format!("Memory '{}' not found", id));
                }

                if let Err(e) = mgr.save() {
                    return make_error(&format!("Failed to save: {}", e));
                }

                let mut result = HashMap::new();
                result.insert("success".to_string(), DriftValue::Bool(true));
                DriftValue::Object(result)
            })
        });
        obj.insert("delete".to_string(), DriftValue::NativeFunction(delete_fn));
    }

    let mgr = Arc::clone(&manager);
    let list_fn: NativeFn = Arc::new(move |_args| {
        let mgr = Arc::clone(&mgr);
        Box::pin(async move {
            let mgr = mgr.lock().await;
            let entries: Vec<DriftValue> = mgr
                .list()
                .iter()
                .map(|e| {
                    let mut obj = HashMap::new();
                    obj.insert("id".to_string(), DriftValue::String(Arc::new(e.id.clone())));
                    obj.insert(
                        "content".to_string(),
                        DriftValue::String(Arc::new(e.content.clone())),
                    );
                    obj.insert("timestamp".to_string(), DriftValue::Number(e.timestamp as f64));
                    DriftValue::Object(obj)
                })
                .collect();
            DriftValue::Array(entries)
        })
    });
    obj.insert("list".to_string(), DriftValue::NativeFunction(list_fn));

    let mgr = Arc::clone(&manager);
    let get_fn: NativeFn = Arc::new(move |args| {
        let mgr = Arc::clone(&mgr);
        Box::pin(async move {
            let id = match args.first() {
                Some(DriftValue::String(s)) => s.as_ref().clone(),
                _ => return make_error("memory.get: id string is required"),
            };

            let mgr = mgr.lock().await;
            match mgr.get(&id) {
                Some(entry) => {
                    let mut obj = HashMap::new();
                    obj.insert("id".to_string(), DriftValue::String(Arc::new(entry.id.clone())));
                    obj.insert(
                        "content".to_string(),
                        DriftValue::String(Arc::new(entry.content.clone())),
                    );
                    obj.insert("timestamp".to_string(), DriftValue::Number(entry.timestamp as f64));
                    DriftValue::Object(obj)
                }
                None => make_error(&format!("Memory '{}' not found", id)),
            }
        })
    });
    obj.insert("get".to_string(), DriftValue::NativeFunction(get_fn));

    obj
}

impl BindingProvider for MemoryBinding {
    fn name(&self) -> &str {
        "memory"
    }

    fn inject(&self, env: &Arc<Environment>) {
        let global_obj = create_memory_object(Arc::clone(&self.global_manager), true);
        let user_obj = create_memory_object(Arc::clone(&self.user_manager), false);
        let project_obj = create_memory_object(Arc::clone(&self.project_manager), false);
        let session_obj = create_memory_object(Arc::clone(&self.session_manager), false);

        let mut memory_obj = HashMap::new();
        memory_obj.insert("global".to_string(), DriftValue::Object(global_obj));
        memory_obj.insert("user".to_string(), DriftValue::Object(user_obj));
        memory_obj.insert("project".to_string(), DriftValue::Object(project_obj));
        memory_obj.insert("session".to_string(), DriftValue::Object(session_obj));

        env.define_const("memory".to_string(), DriftValue::Object(memory_obj));
    }
}

fn make_error(message: &str) -> DriftValue {
    let mut obj = HashMap::new();
    obj.insert("success".to_string(), DriftValue::Bool(false));
    obj.insert("error".to_string(), DriftValue::String(Arc::new(message.to_string())));
    DriftValue::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn make_test_binding() -> MemoryBinding {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("global-memories.yaml");
        let user_path = dir.path().join("user-memories.yaml");
        let project_path = dir.path().join("project-memories.yaml");
        let session_path = dir.path().join("session-memories.yaml");

        MemoryBinding::with_managers(
            Arc::new(Mutex::new(MemoryManager::with_storage(global_path))),
            Arc::new(Mutex::new(MemoryManager::with_storage(user_path))),
            Arc::new(Mutex::new(MemoryManager::with_storage(project_path))),
            Arc::new(Mutex::new(MemoryManager::with_storage(session_path))),
        )
    }

    #[test]
    fn test_memory_binding_name() {
        let binding = make_test_binding();
        assert_eq!(binding.name(), "memory");
    }

    #[tokio::test]
    async fn test_memory_binding_inject_creates_all_four_scopes() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let memory = env.get("memory").unwrap();
        match memory {
            DriftValue::Object(obj) => {
                assert!(obj.contains_key("global"));
                assert!(obj.contains_key("user"));
                assert!(obj.contains_key("project"));
                assert!(obj.contains_key("session"));
            }
            _ => panic!("Expected Object for memory"),
        }
    }

    #[tokio::test]
    async fn test_memory_user_add() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let add_fn = get_memory_fn(&env, "user", "add");
        let result = add_fn(vec![DriftValue::String(Arc::new("user memory 1".to_string()))]).await;

        match result {
            DriftValue::Object(obj) => {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(true)));
                assert!(obj.contains_key("id"));
            }
            _ => panic!("Expected Object result"),
        }
    }

    #[tokio::test]
    async fn test_memory_global_write_is_rejected() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let add_fn = get_memory_fn(&env, "global", "add");
        let result = add_fn(vec![DriftValue::String(Arc::new("should fail".to_string()))]).await;

        match result {
            DriftValue::Object(obj) => {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(false)));
                if let DriftValue::String(e) = obj.get("error").unwrap() {
                    assert!(e.contains("read-only"));
                }
            }
            _ => panic!("Expected Object result"),
        }
    }

    #[tokio::test]
    async fn test_memory_list() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let add_fn = get_memory_fn(&env, "user", "add");
        add_fn(vec![DriftValue::String(Arc::new("memory 1".to_string()))]).await;
        add_fn(vec![DriftValue::String(Arc::new("memory 2".to_string()))]).await;

        let list_fn = get_memory_fn(&env, "user", "list");
        let result = list_fn(vec![]).await;

        match result {
            DriftValue::Array(arr) => {
                assert_eq!(arr.len(), 2);
            }
            _ => panic!("Expected Array result"),
        }
    }

    #[tokio::test]
    async fn test_memory_session_add() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let add_fn = get_memory_fn(&env, "session", "add");
        let result = add_fn(vec![DriftValue::String(Arc::new("session memory".to_string()))]).await;

        match result {
            DriftValue::Object(obj) => {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(true)));
            }
            _ => panic!("Expected Object result"),
        }
    }

    #[tokio::test]
    async fn test_memory_get() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let add_fn = get_memory_fn(&env, "user", "add");
        let add_result =
            add_fn(vec![DriftValue::String(Arc::new("test memory".to_string()))]).await;

        let id = match &add_result {
            DriftValue::Object(obj) => match obj.get("id").unwrap() {
                DriftValue::String(s) => s.as_ref().clone(),
                _ => panic!("Expected String id"),
            },
            _ => panic!("Expected Object result"),
        };

        let get_fn = get_memory_fn(&env, "user", "get");
        let result = get_fn(vec![DriftValue::String(Arc::new(id))]).await;

        match result {
            DriftValue::Object(obj) => {
                if let DriftValue::String(content) = obj.get("content").unwrap() {
                    assert_eq!(content.as_ref(), "test memory");
                }
            }
            _ => panic!("Expected Object result"),
        }
    }

    #[tokio::test]
    async fn test_memory_update() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let add_fn = get_memory_fn(&env, "user", "add");
        let add_result = add_fn(vec![DriftValue::String(Arc::new("original".to_string()))]).await;

        let id = match &add_result {
            DriftValue::Object(obj) => match obj.get("id").unwrap() {
                DriftValue::String(s) => s.as_ref().clone(),
                _ => panic!("Expected String id"),
            },
            _ => panic!("Expected Object result"),
        };

        let update_fn = get_memory_fn(&env, "user", "update");
        let result = update_fn(vec![
            DriftValue::String(Arc::new(id)),
            DriftValue::String(Arc::new("updated".to_string())),
        ])
        .await;

        match result {
            DriftValue::Object(obj) => {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(true)));
            }
            _ => panic!("Expected Object result"),
        }
    }

    #[tokio::test]
    async fn test_memory_delete() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let add_fn = get_memory_fn(&env, "user", "add");
        let add_result = add_fn(vec![DriftValue::String(Arc::new("to delete".to_string()))]).await;

        let id = match &add_result {
            DriftValue::Object(obj) => match obj.get("id").unwrap() {
                DriftValue::String(s) => s.as_ref().clone(),
                _ => panic!("Expected String id"),
            },
            _ => panic!("Expected Object result"),
        };

        let delete_fn = get_memory_fn(&env, "user", "delete");
        let result = delete_fn(vec![DriftValue::String(Arc::new(id))]).await;

        match result {
            DriftValue::Object(obj) => {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(true)));
            }
            _ => panic!("Expected Object result"),
        }

        let list_fn = get_memory_fn(&env, "user", "list");
        let list_result = list_fn(vec![]).await;
        match list_result {
            DriftValue::Array(arr) => assert!(arr.is_empty()),
            _ => panic!("Expected Array"),
        }
    }

    #[tokio::test]
    async fn test_memory_add_invalid_args() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let add_fn = get_memory_fn(&env, "user", "add");
        let result = add_fn(vec![DriftValue::Number(42.0)]).await;

        match result {
            DriftValue::Object(obj) => {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(false)));
            }
            _ => panic!("Expected Object result"),
        }
    }

    #[tokio::test]
    async fn test_memory_get_nonexistent() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let get_fn = get_memory_fn(&env, "user", "get");
        let result = get_fn(vec![DriftValue::String(Arc::new("nonexistent".to_string()))]).await;

        match result {
            DriftValue::Object(obj) => {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(false)));
            }
            _ => panic!("Expected Object result"),
        }
    }

    #[tokio::test]
    async fn test_memory_user_and_project_isolated() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let user_add = get_memory_fn(&env, "user", "add");
        user_add(vec![DriftValue::String(Arc::new("user only".to_string()))]).await;

        let user_list = get_memory_fn(&env, "user", "list");
        let project_list = get_memory_fn(&env, "project", "list");

        let user_result = user_list(vec![]).await;
        let project_result = project_list(vec![]).await;

        match user_result {
            DriftValue::Array(arr) => assert_eq!(arr.len(), 1),
            _ => panic!("Expected Array"),
        }
        match project_result {
            DriftValue::Array(arr) => assert!(arr.is_empty()),
            _ => panic!("Expected Array"),
        }
    }

    #[test]
    fn test_derive_project_name() {
        let path = PathBuf::from("/Users/test/my-project");
        assert_eq!(derive_project_name(&path), "-Users-test-my-project");
    }

    #[test]
    fn test_derive_project_name_relative() {
        let path = PathBuf::from("relative/path");
        assert_eq!(derive_project_name(&path), "relative-path");
    }

    #[tokio::test]
    async fn test_layered_prompt_includes_all_scopes() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let user_add = get_memory_fn(&env, "user", "add");
        let project_add = get_memory_fn(&env, "project", "add");
        let session_add = get_memory_fn(&env, "session", "add");
        user_add(vec![DriftValue::String(Arc::new("user memory".to_string()))]).await;
        project_add(vec![DriftValue::String(Arc::new("project memory".to_string()))]).await;
        session_add(vec![DriftValue::String(Arc::new("session memory".to_string()))]).await;

        let prompt = binding.as_layered_prompt().await;
        assert!(prompt.contains("### Session"));
        assert!(prompt.contains("session memory"));
        assert!(prompt.contains("### Project"));
        assert!(prompt.contains("project memory"));
        assert!(prompt.contains("### User"));
        assert!(prompt.contains("user memory"));
    }

    #[tokio::test]
    async fn test_layered_prompt_dedup_across_scopes() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        // Same content in user and session — should only appear once (session wins)
        let user_add = get_memory_fn(&env, "user", "add");
        let session_add = get_memory_fn(&env, "session", "add");
        user_add(vec![DriftValue::String(Arc::new("duplicate content".to_string()))]).await;
        session_add(vec![DriftValue::String(Arc::new("duplicate content".to_string()))]).await;

        let prompt = binding.as_layered_prompt().await;
        // "duplicate content" should appear exactly once
        let count = prompt.matches("duplicate content").count();
        assert_eq!(count, 1, "duplicate content should be deduplicated across scopes");
    }

    #[tokio::test]
    async fn test_layered_prompt_empty_when_no_memories() {
        let binding = make_test_binding();
        let prompt = binding.as_layered_prompt().await;
        assert!(prompt.is_empty());
    }

    #[tokio::test]
    async fn test_promote_moves_between_scopes() {
        let binding = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        // Add to session
        let session_add = get_memory_fn(&env, "session", "add");
        let result =
            session_add(vec![DriftValue::String(Arc::new("promote me".to_string()))]).await;
        let id = match &result {
            DriftValue::Object(obj) => match obj.get("id").unwrap() {
                DriftValue::String(s) => s.as_ref().clone(),
                _ => panic!("Expected String id"),
            },
            _ => panic!("Expected Object result"),
        };

        // Promote to project
        binding.promote("session", &id, "project").await.unwrap();

        // Session should be empty, project should have 1
        let session_list = get_memory_fn(&env, "session", "list");
        let project_list = get_memory_fn(&env, "project", "list");
        match session_list(vec![]).await {
            DriftValue::Array(arr) => {
                assert!(arr.is_empty(), "session should be empty after promote")
            }
            _ => panic!("Expected Array"),
        }
        match project_list(vec![]).await {
            DriftValue::Array(arr) => {
                assert_eq!(arr.len(), 1, "project should have promoted memory")
            }
            _ => panic!("Expected Array"),
        }
    }

    #[test]
    fn test_scope_manager_unknown_scope() {
        let binding = make_test_binding();
        assert!(binding.scope_manager("bogus").is_err());
    }

    #[test]
    fn test_scope_manager_valid_scopes() {
        let binding = make_test_binding();
        assert!(binding.scope_manager("global").is_ok());
        assert!(binding.scope_manager("user").is_ok());
        assert!(binding.scope_manager("project").is_ok());
        assert!(binding.scope_manager("session").is_ok());
    }

    fn get_memory_fn(env: &Environment, scope: &str, method: &str) -> NativeFn {
        match env.get("memory").unwrap() {
            DriftValue::Object(obj) => match obj.get(scope).unwrap() {
                DriftValue::Object(scope_obj) => match scope_obj.get(method).unwrap() {
                    DriftValue::NativeFunction(f) => f.clone(),
                    _ => panic!("expected NativeFunction for {}", method),
                },
                _ => panic!("expected Object for {}", scope),
            },
            _ => panic!("expected Object for memory"),
        }
    }

    /// A freshly constructed `MemoryBinding` has no session-scope storage
    /// path configured — `memory_add(scope: "session")` fails until
    /// `new_session` is called. Regression guard for the underlying defect:
    /// `handle_prompt_request` previously never called `new_session` at all.
    #[tokio::test]
    async fn session_scope_has_no_storage_until_new_session_is_called() {
        let binding = MemoryBinding::empty();
        let mgr = binding.session_manager();
        assert!(mgr.lock().await.storage_path().is_none());
    }

    /// Covers `new_session`'s storage setup, idempotency, and disk-load
    /// behavior together in one test (rather than three parallel tests) to
    /// avoid mutating the process-global `HOME` env var from concurrent test
    /// threads, which `MemoryBinding::new`/`new_session` read via
    /// `dirs::home_dir()`.
    ///
    /// - `new_session` sets the session-scope storage path, unblocking saves
    ///   (regression guard for the underlying defect: `handle_prompt_request`
    ///   previously never called `new_session` at all, so `memory_add(scope:
    ///   "session")` always failed with "No storage path configured").
    /// - A second `new_session` call for the same session id (as now happens
    ///   on every `session/prompt` turn, not just session creation) must NOT
    ///   discard entries added via `memory_add` in between.
    /// - A session restored across a process restart must recover its
    ///   previously persisted session-scope memories, not start that scope
    ///   over empty.
    #[tokio::test]
    async fn new_session_configures_is_idempotent_and_loads_persisted_entries() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();

        // SAFETY: this crate's test binary runs these HOME-dependent
        // assertions in a single sequential test function specifically so no
        // other test thread observes or mutates HOME concurrently.
        unsafe { std::env::set_var("HOME", &home) };

        let binding = MemoryBinding::new(&cwd).expect("HOME is set");
        binding.new_session(&cwd, "sess-1").await;
        {
            let mgr = binding.session_manager();
            let mut guard = mgr.lock().await;
            assert!(guard.storage_path().is_some());
            assert!(guard.append_content("added mid-session".to_string()));
            guard.save().expect("save must succeed once storage_path is configured");
        }

        // Simulate the next turn's call at the top of handle_prompt_request:
        // must not wipe the entry just added.
        binding.new_session(&cwd, "sess-1").await;
        {
            let mgr = binding.session_manager();
            let guard = mgr.lock().await;
            assert_eq!(
                guard.list().len(),
                1,
                "a second new_session call for the same session must not wipe prior entries"
            );
        }

        // A fresh binding (simulating a process restart) restoring the same
        // session id must load the persisted entry back in.
        let restarted = MemoryBinding::new(&cwd).expect("HOME is set");
        restarted.new_session(&cwd, "sess-1").await;
        let mgr = restarted.session_manager();
        let guard = mgr.lock().await;
        assert_eq!(guard.list().len(), 1);
        assert_eq!(guard.list()[0].content, "added mid-session");
    }
}
