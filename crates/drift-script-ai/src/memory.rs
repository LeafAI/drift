//! Memory binding for Drift Script — `memory.user` and `memory.project`.
//!
//! Provides script access to persistent memory storage for user-level
//! and project-level memories.

use std::collections::HashMap;
#[cfg(test)]
use std::path::PathBuf;
use std::sync::Arc;

use drift_core::{MemoryEntry, MemoryManager};
use drift_script::value::{DriftValue, NativeFn};
use drift_script::{BindingProvider, Environment};
use tokio::sync::Mutex;

/// Binding provider that exposes `memory.user` and `memory.project`.
#[derive(Clone)]
pub struct MemoryBinding {
    user_manager: Arc<Mutex<MemoryManager>>,
    project_manager: Arc<Mutex<MemoryManager>>,
}

impl MemoryBinding {
    /// Creates a new MemoryBinding with auto-resolved storage paths.
    ///
    /// - User memories: `~/.drift/memories.yaml`
    /// - Project memories: `~/.drift/projects/-sanitized-cwd/memories.yaml`
    pub fn new() -> Option<Self> {
        let home = dirs::home_dir()?;
        let user_path = home.join(".drift").join("memories.yaml");
        let user_manager = MemoryManager::with_storage(user_path);

        let cwd = std::env::current_dir().ok()?;
        let sanitized = sanitize_path(&cwd);
        let project_path = home
            .join(".drift")
            .join("projects")
            .join(sanitized)
            .join("memories.yaml");
        let project_manager = MemoryManager::with_storage(project_path);

        Some(Self {
            user_manager: Arc::new(Mutex::new(user_manager)),
            project_manager: Arc::new(Mutex::new(project_manager)),
        })
    }

    /// Creates a MemoryBinding with explicit managers (for testing).
    pub fn with_managers(
        user_manager: Arc<Mutex<MemoryManager>>,
        project_manager: Arc<Mutex<MemoryManager>>,
    ) -> Self {
        Self {
            user_manager,
            project_manager,
        }
    }

    /// Returns the user memory manager for external access.
    pub fn user_manager(&self) -> Arc<Mutex<MemoryManager>> {
        Arc::clone(&self.user_manager)
    }

    /// Returns the project memory manager for external access.
    pub fn project_manager(&self) -> Arc<Mutex<MemoryManager>> {
        Arc::clone(&self.project_manager)
    }

    /// Loads both managers from disk.
    pub async fn load(&self) -> Result<(), drift_core::CoreError> {
        let mut user = self.user_manager.lock().await;
        user.load()?;
        drop(user);

        let mut project = self.project_manager.lock().await;
        project.load()?;
        Ok(())
    }

    /// Saves both managers to disk.
    pub async fn save(&self) -> Result<(), drift_core::CoreError> {
        let user = self.user_manager.lock().await;
        user.save()?;
        drop(user);

        let project = self.project_manager.lock().await;
        project.save()?;
        Ok(())
    }
}

/// Sanitizes an absolute path by replacing `/` with `-` for use as a directory name.
fn sanitize_path(path: &std::path::Path) -> String {
    let s = path.to_string_lossy();
    let sanitized = s.strip_prefix('/').unwrap_or(&s);
    sanitized.replace('/', "-")
}

fn create_memory_object(manager: Arc<Mutex<MemoryManager>>) -> HashMap<String, DriftValue> {
    let mut obj = HashMap::new();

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
                    obj.insert(
                        "timestamp".to_string(),
                        DriftValue::Number(e.timestamp as f64),
                    );
                    DriftValue::Object(obj)
                })
                .collect();
            DriftValue::Array(entries)
        })
    });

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
                    obj.insert(
                        "timestamp".to_string(),
                        DriftValue::Number(entry.timestamp as f64),
                    );
                    DriftValue::Object(obj)
                }
                None => make_error(&format!("Memory '{}' not found", id)),
            }
        })
    });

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

    obj.insert("add".to_string(), DriftValue::NativeFunction(add_fn));
    obj.insert("list".to_string(), DriftValue::NativeFunction(list_fn));
    obj.insert("get".to_string(), DriftValue::NativeFunction(get_fn));
    obj.insert("update".to_string(), DriftValue::NativeFunction(update_fn));
    obj.insert("delete".to_string(), DriftValue::NativeFunction(delete_fn));
    obj
}

impl BindingProvider for MemoryBinding {
    fn name(&self) -> &str {
        "memory"
    }

    fn inject(&self, env: &Arc<Environment>) {
        let user_obj = create_memory_object(Arc::clone(&self.user_manager));
        let project_obj = create_memory_object(Arc::clone(&self.project_manager));

        let mut memory_obj = HashMap::new();
        memory_obj.insert("user".to_string(), DriftValue::Object(user_obj));
        memory_obj.insert("project".to_string(), DriftValue::Object(project_obj));

        env.define_const("memory".to_string(), DriftValue::Object(memory_obj));
    }
}

fn make_error(message: &str) -> DriftValue {
    let mut obj = HashMap::new();
    obj.insert("success".to_string(), DriftValue::Bool(false));
    obj.insert(
        "error".to_string(),
        DriftValue::String(Arc::new(message.to_string())),
    );
    DriftValue::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn make_test_binding() -> (MemoryBinding, PathBuf, PathBuf) {
        let dir = tempdir().unwrap();
        let user_path = dir.path().join("user-memories.yaml");
        let project_path = dir.path().join("project-memories.yaml");

        let user_manager = MemoryManager::with_storage(user_path.clone());
        let project_manager = MemoryManager::with_storage(project_path.clone());

        let binding = MemoryBinding::with_managers(
            Arc::new(Mutex::new(user_manager)),
            Arc::new(Mutex::new(project_manager)),
        );
        (binding, user_path, project_path)
    }

    #[test]
    fn test_memory_binding_name() {
        let (binding, _u, _p) = make_test_binding();
        assert_eq!(binding.name(), "memory");
    }

    #[tokio::test]
    async fn test_memory_binding_inject_creates_structure() {
        let (binding, _u, _p) = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let memory = env.get("memory").unwrap();
        match memory {
            DriftValue::Object(obj) => {
                assert!(obj.contains_key("user"));
                assert!(obj.contains_key("project"));
                if let DriftValue::Object(user_obj) = obj.get("user").unwrap() {
                    assert!(user_obj.contains_key("add"));
                    assert!(user_obj.contains_key("list"));
                    assert!(user_obj.contains_key("get"));
                    assert!(user_obj.contains_key("update"));
                    assert!(user_obj.contains_key("delete"));
                }
            }
            _ => panic!("Expected Object for memory"),
        }
    }

    #[tokio::test]
    async fn test_memory_user_add() {
        let (binding, _u, _p) = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let add_fn = get_memory_fn(&env, "user", "add");
        let result = add_fn(vec![DriftValue::String(Arc::new("user memory 1".to_string()))]).await;

        match result {
            DriftValue::Object(obj) => {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(true)));
                assert!(obj.get("id").is_some());
            }
            _ => panic!("Expected Object result"),
        }
    }

    #[tokio::test]
    async fn test_memory_project_add() {
        let (binding, _u, _p) = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let add_fn = get_memory_fn(&env, "project", "add");
        let result = add_fn(vec![DriftValue::String(Arc::new("project memory 1".to_string()))]).await;

        match result {
            DriftValue::Object(obj) => {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(true)));
            }
            _ => panic!("Expected Object result"),
        }
    }

    #[tokio::test]
    async fn test_memory_list() {
        let (binding, _u, _p) = make_test_binding();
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
    async fn test_memory_get() {
        let (binding, _u, _p) = make_test_binding();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let add_fn = get_memory_fn(&env, "user", "add");
        let add_result = add_fn(vec![DriftValue::String(Arc::new("test memory".to_string()))]).await;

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
        let (binding, _u, _p) = make_test_binding();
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
        let (binding, _u, _p) = make_test_binding();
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
        let (binding, _u, _p) = make_test_binding();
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
        let (binding, _u, _p) = make_test_binding();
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
        let (binding, _u, _p) = make_test_binding();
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
    fn test_sanitize_path() {
        let path = PathBuf::from("/Users/test/my-project");
        assert_eq!(sanitize_path(&path), "Users-test-my-project");
    }

    #[test]
    fn test_sanitize_path_no_leading_slash() {
        let path = PathBuf::from("relative/path");
        assert_eq!(sanitize_path(&path), "relative-path");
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
}
