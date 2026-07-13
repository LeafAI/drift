//! Memory management ACP tools.
//!
//! Provides ACP tools for managing the 4-scope memory system
//! (global/user/project/session) via the MemoryBinding.

use drift_script_ai::MemoryBinding;
use drift_tools::Tool;
use std::sync::Arc;

/// Helper to block on a future from sync Tool::execute context.
fn block_on<F: std::future::Future>(f: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(f)),
        Err(_) => tokio::runtime::Runtime::new().unwrap().block_on(f),
    }
}

/// Tool: adds a memory entry to a scope.
pub struct MemoryAddTool {
    binding: Arc<MemoryBinding>,
}

impl MemoryAddTool {
    pub fn new(binding: Arc<MemoryBinding>) -> Self {
        Self { binding }
    }
}

impl Tool for MemoryAddTool {
    fn name(&self) -> &str {
        "memory_add"
    }

    fn description(&self) -> &str {
        "Add a memory entry to a scope (global, user, project, or session)."
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "scope": {
                    "type": "string",
                    "enum": ["global", "user", "project", "session"],
                    "description": "Memory scope to write to."
                },
                "content": {
                    "type": "string",
                    "description": "Memory content to store."
                }
            },
            "required": ["scope", "content"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let scope = input["scope"]
            .as_str()
            .ok_or_else(|| "missing 'scope' field".to_string())?;
        let content = input["content"]
            .as_str()
            .ok_or_else(|| "missing 'content' field".to_string())?;

        let mgr = self
            .binding
            .scope_manager(scope)
            .map_err(|e| format!("invalid scope: {e}"))?;

        block_on(async {
            let mut m = mgr.lock().await;
            let entry = drift_core::MemoryEntry::new(content.to_string());
            let id = entry.id.clone();
            if m.append(entry) {
                if let Err(e) = m.save() {
                    return Ok(serde_json::json!({
                        "success": false,
                        "error": format!("saved to memory but persist failed: {}", e)
                    }));
                }
                Ok(serde_json::json!({
                    "success": true,
                    "id": id,
                    "scope": scope,
                    "content": content
                }))
            } else {
                Ok(serde_json::json!({
                    "success": false,
                    "error": "duplicate content already exists in this scope"
                }))
            }
        })
    }
}

/// Tool: lists memory entries, optionally filtered by scope.
pub struct MemoryListTool {
    binding: Arc<MemoryBinding>,
}

impl MemoryListTool {
    pub fn new(binding: Arc<MemoryBinding>) -> Self {
        Self { binding }
    }
}

impl Tool for MemoryListTool {
    fn name(&self) -> &str {
        "memory_list"
    }

    fn description(&self) -> &str {
        "List memory entries, optionally filtered by scope. Without a scope, returns the full layered prompt."
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "scope": {
                    "type": "string",
                    "enum": ["global", "user", "project", "session"],
                    "description": "Optional scope to filter by. Omit for all scopes."
                }
            },
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let scope = input["scope"].as_str();

        block_on(async {
            if let Some(s) = scope {
                let mgr = self
                    .binding
                    .scope_manager(s)
                    .map_err(|e| format!("invalid scope: {e}"))?;
                let m = mgr.lock().await;
                let entries: Vec<serde_json::Value> = m
                    .list()
                    .iter()
                    .map(|e| {
                        serde_json::json!({
                            "id": e.id,
                            "content": e.content,
                            "timestamp": e.timestamp
                        })
                    })
                    .collect();
                Ok(serde_json::json!({ "scope": s, "entries": entries }))
            } else {
                let text = self.binding.as_layered_prompt().await;
                Ok(serde_json::json!({ "prompt": text }))
            }
        })
    }
}

/// Tool: deletes a memory entry by ID from a scope.
pub struct MemoryDeleteTool {
    binding: Arc<MemoryBinding>,
}

impl MemoryDeleteTool {
    pub fn new(binding: Arc<MemoryBinding>) -> Self {
        Self { binding }
    }
}

impl Tool for MemoryDeleteTool {
    fn name(&self) -> &str {
        "memory_delete"
    }

    fn description(&self) -> &str {
        "Delete a memory entry by its ID from a scope."
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "scope": {
                    "type": "string",
                    "enum": ["global", "user", "project", "session"],
                    "description": "Memory scope to delete from."
                },
                "id": {
                    "type": "string",
                    "description": "ID of the memory entry to delete."
                }
            },
            "required": ["scope", "id"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let scope = input["scope"]
            .as_str()
            .ok_or_else(|| "missing 'scope' field".to_string())?;
        let id = input["id"]
            .as_str()
            .ok_or_else(|| "missing 'id' field".to_string())?;

        let mgr = self
            .binding
            .scope_manager(scope)
            .map_err(|e| format!("invalid scope: {e}"))?;

        block_on(async {
            let mut m = mgr.lock().await;
            if m.delete(id) {
                if let Err(e) = m.save() {
                    return Ok(serde_json::json!({
                        "success": false,
                        "error": format!("deleted from memory but persist failed: {}", e)
                    }));
                }
                Ok(serde_json::json!({ "success": true }))
            } else {
                Ok(serde_json::json!({
                    "success": false,
                    "error": format!("memory [{id}] not found in scope '{scope}'")
                }))
            }
        })
    }
}

/// Tool: promotes a memory from one scope to another.
pub struct MemoryPromoteTool {
    binding: Arc<MemoryBinding>,
}

impl MemoryPromoteTool {
    pub fn new(binding: Arc<MemoryBinding>) -> Self {
        Self { binding }
    }
}

impl Tool for MemoryPromoteTool {
    fn name(&self) -> &str {
        "memory_promote"
    }

    fn description(&self) -> &str {
        "Promote a memory from one scope to another (copies content, deletes from source)."
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "source_scope": {
                    "type": "string",
                    "enum": ["global", "user", "project", "session"],
                    "description": "Source scope to move from."
                },
                "id": {
                    "type": "string",
                    "description": "ID of the memory entry to promote."
                },
                "target_scope": {
                    "type": "string",
                    "enum": ["global", "user", "project", "session"],
                    "description": "Target scope to promote to."
                }
            },
            "required": ["source_scope", "id", "target_scope"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let source = input["source_scope"]
            .as_str()
            .ok_or_else(|| "missing 'source_scope' field".to_string())?;
        let id = input["id"]
            .as_str()
            .ok_or_else(|| "missing 'id' field".to_string())?;
        let target = input["target_scope"]
            .as_str()
            .ok_or_else(|| "missing 'target_scope' field".to_string())?;

        block_on(async {
            match self.binding.promote(source, id, target).await {
                Ok(()) => Ok(serde_json::json!({ "success": true })),
                Err(e) => Ok(serde_json::json!({
                    "success": false,
                    "error": e
                })),
            }
        })
    }
}
