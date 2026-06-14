//! Drift Tools - ACP Compatible Built-in Tools
//!
//! Collection of 25+ ACP-compatible built-in tools for the Drift AI Agent framework.

use drift_core::permissions::{Permission, PermissionError, PermissionSet};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub trait Tool: Sync + Send {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "additionalProperties": true
        }))
        .unwrap_or_else(|_| serde_json::from_value(serde_json::json!(true)).unwrap())
    }
    fn required_permissions(&self, _input: &serde_json::Value) -> Vec<Permission> {
        Vec::new()
    }
    fn execute(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>>;
}

#[derive(Error, Debug)]
pub enum ToolError {
    #[error("Tool execution failed: {0}")]
    ExecutionError(String),

    #[error("Invalid tool input: {0}")]
    InvalidInput(String),

    #[error("Tool not found: {0}")]
    ToolNotFound(String),

    #[error("JSON serialization error: {0}")]
    JsonError(#[from] serde_json::Error),

    #[error("Regex compilation error: {0}")]
    RegexError(#[from] grep_regex::Error),
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ToolInput {
    pub name: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ToolOutput {
    pub success: bool,
    pub result: serde_json::Value,
    pub error: Option<String>,
}

pub mod mcp_client;
pub mod mcp_config;
pub mod tools;
pub use mcp_client::{McpClientManager, McpClientProvider, McpError, McpToolInfo};
pub use mcp_config::{
    McpConfigError, McpConfigSource, McpServerConfig, McpServerWithSource, McpServersConfig,
    McpTransport,
};
pub use tools::directory::{DirectoryCreateTool, DirectoryListTool};
pub use tools::file::{FileGrepTool, FileInfoTool, FileReadTool, FileSearchTool, FileWriteTool};
pub use tools::file_ops::{
    FileAppendTool, FileCopyTool, FileDeleteTool, FileEditTool, FileExistsTool, FileGlobTool,
    FileMoveTool,
};
pub use tools::script::ScriptExecTool;
pub use tools::shell::ShellExecTool;
pub use tools::web::{WebDownloadTool, WebFetchTool};

#[derive(Default)]
pub struct ToolRegistry {
    tools: std::collections::HashMap<String, Box<dyn Tool + Sync + Send>>,
    permissions: Option<PermissionSet>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self { tools: std::collections::HashMap::new(), permissions: None }
    }

    pub fn set_permissions(&mut self, permissions: PermissionSet) {
        self.permissions = Some(permissions);
    }

    pub fn register<T: Tool + Sync + Send + 'static>(&mut self, name: &str, tool: T) {
        self.tools.insert(name.to_string(), Box::new(tool));
    }

    pub fn get(&self, name: &str) -> Option<&(dyn Tool + Sync + Send)> {
        self.tools.get(name).map(|tool| tool.as_ref())
    }

    pub fn list(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    pub fn check_tool_permissions(
        &self,
        name: &str,
        input: &serde_json::Value,
    ) -> Result<(), PermissionError> {
        let tool = self
            .get(name)
            .ok_or_else(|| PermissionError::Denied(format!("Tool not found: {}", name)))?;

        let required_permissions = tool.required_permissions(input);

        if required_permissions.is_empty() {
            return Ok(());
        }

        let permissions = self
            .permissions
            .as_ref()
            .ok_or_else(|| PermissionError::Denied("No permissions configured".to_string()))?;

        for perm in required_permissions {
            permissions.check(&perm)?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tool_registry_register_and_get() {
        let mut registry = ToolRegistry::new();

        struct MockTool;
        impl Tool for MockTool {
            fn name(&self) -> &str {
                "mock"
            }
            fn description(&self) -> &str {
                "A mock tool"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("result"))
            }
        }

        registry.register("mock_tool", MockTool);
        assert!(registry.get("mock_tool").is_some());
    }

    #[test]
    fn test_tool_registry_get_nonexistent() {
        let registry = ToolRegistry::new();
        assert!(registry.get("nonexistent").is_none());
    }

    #[test]
    fn test_tool_registry_list() {
        let mut registry = ToolRegistry::new();

        struct MockTool1;
        impl Tool for MockTool1 {
            fn name(&self) -> &str {
                "mock1"
            }
            fn description(&self) -> &str {
                "Mock 1"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("result"))
            }
        }

        struct MockTool2;
        impl Tool for MockTool2 {
            fn name(&self) -> &str {
                "mock2"
            }
            fn description(&self) -> &str {
                "Mock 2"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("result"))
            }
        }

        registry.register("tool1", MockTool1);
        registry.register("tool2", MockTool2);

        let tools = registry.list();
        assert_eq!(tools.len(), 2);
        assert!(tools.contains(&"tool1".to_string()));
        assert!(tools.contains(&"tool2".to_string()));
    }

    #[test]
    fn test_tool_registry_default() {
        let registry = ToolRegistry::default();
        assert!(registry.list().is_empty());
    }

    #[test]
    fn test_tool_registry_get_returns_dyn_tool_ref() {
        let mut registry = ToolRegistry::new();

        struct MockTool;
        impl Tool for MockTool {
            fn name(&self) -> &str {
                "mock"
            }
            fn description(&self) -> &str {
                "A mock tool"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("result"))
            }
        }

        registry.register("mock_tool", MockTool);
        let tool = registry.get("mock_tool").expect("Tool should exist");
        assert_eq!(tool.name(), "mock");
        let result = tool.execute(&serde_json::json!({})).unwrap();
        assert_eq!(result, serde_json::json!("result"));
    }

    #[test]
    fn test_tool_input_serialization() {
        let input = ToolInput {
            name: "test_tool".to_string(),
            parameters: serde_json::json!({"key": "value"}),
        };

        let json = serde_json::to_string(&input).unwrap();
        let deserialized: ToolInput = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.name, "test_tool");
        assert_eq!(deserialized.parameters["key"], "value");
    }

    #[test]
    fn test_tool_without_required_permissions_passes() {
        let mut registry = ToolRegistry::new();

        struct NoPermTool;
        impl Tool for NoPermTool {
            fn name(&self) -> &str {
                "no_perm"
            }
            fn description(&self) -> &str {
                "No permissions needed"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        registry.register("no_perm_tool", NoPermTool);
        let result = registry.check_tool_permissions("no_perm_tool", &serde_json::json!({}));
        assert!(result.is_ok());
    }

    #[test]
    fn test_tool_with_permissions_no_configured_permissions_fails() {
        let mut registry = ToolRegistry::new();

        struct FsReadTool;
        impl Tool for FsReadTool {
            fn name(&self) -> &str {
                "fs_read"
            }
            fn description(&self) -> &str {
                "Reads files"
            }
            fn required_permissions(&self, _input: &serde_json::Value) -> Vec<Permission> {
                vec![Permission::FsRead("/tmp/test".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        registry.register("fs_read_tool", FsReadTool);
        let result = registry.check_tool_permissions("fs_read_tool", &serde_json::json!({}));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("No permissions configured"));
    }

    #[test]
    fn test_tool_with_permissions_allowed_passes() {
        let mut registry = ToolRegistry::new();

        struct FsReadTool;
        impl Tool for FsReadTool {
            fn name(&self) -> &str {
                "fs_read"
            }
            fn description(&self) -> &str {
                "Reads files"
            }
            fn required_permissions(&self, _input: &serde_json::Value) -> Vec<Permission> {
                vec![Permission::FsRead("/tmp/test".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("fs:read:*");
        registry.set_permissions(perms);

        registry.register("fs_read_tool", FsReadTool);
        let result = registry.check_tool_permissions("fs_read_tool", &serde_json::json!({}));
        assert!(result.is_ok());
    }

    #[test]
    fn test_tool_with_permissions_denied_fails() {
        let mut registry = ToolRegistry::new();

        struct FsReadTool;
        impl Tool for FsReadTool {
            fn name(&self) -> &str {
                "fs_read"
            }
            fn description(&self) -> &str {
                "Reads files"
            }
            fn required_permissions(&self, _input: &serde_json::Value) -> Vec<Permission> {
                vec![Permission::FsRead("/etc/passwd".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("fs:read:*");
        perms.deny("fs:read:/etc/*");
        registry.set_permissions(perms);

        registry.register("fs_read_tool", FsReadTool);
        let result = registry.check_tool_permissions("fs_read_tool", &serde_json::json!({}));
        assert!(result.is_err());
    }

    #[test]
    fn test_tool_with_multiple_permissions_all_allowed() {
        let mut registry = ToolRegistry::new();

        struct MultiPermTool;
        impl Tool for MultiPermTool {
            fn name(&self) -> &str {
                "multi_perm"
            }
            fn description(&self) -> &str {
                "Multiple permissions"
            }
            fn required_permissions(&self, _input: &serde_json::Value) -> Vec<Permission> {
                vec![
                    Permission::FsRead("/tmp/file".to_string()),
                    Permission::HttpFetch("https://api.example.com".to_string()),
                ]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("fs:read:*");
        perms.allow("http:fetch:*");
        registry.set_permissions(perms);

        registry.register("multi_perm_tool", MultiPermTool);
        let result = registry.check_tool_permissions("multi_perm_tool", &serde_json::json!({}));
        assert!(result.is_ok());
    }

    #[test]
    fn test_tool_with_multiple_permissions_one_denied() {
        let mut registry = ToolRegistry::new();

        struct MultiPermTool;
        impl Tool for MultiPermTool {
            fn name(&self) -> &str {
                "multi_perm"
            }
            fn description(&self) -> &str {
                "Multiple permissions"
            }
            fn required_permissions(&self, _input: &serde_json::Value) -> Vec<Permission> {
                vec![
                    Permission::FsRead("/tmp/file".to_string()),
                    Permission::HttpFetch("https://api.example.com".to_string()),
                ]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("fs:read:*");
        perms.allow("http:fetch:https://trusted.com");
        registry.set_permissions(perms);

        registry.register("multi_perm_tool", MultiPermTool);
        let result = registry.check_tool_permissions("multi_perm_tool", &serde_json::json!({}));
        assert!(result.is_err());
    }

    #[test]
    fn test_tool_permissions_with_wildcard_patterns() {
        let mut registry = ToolRegistry::new();

        struct ShellTool;
        impl Tool for ShellTool {
            fn name(&self) -> &str {
                "shell"
            }
            fn description(&self) -> &str {
                "Shell commands"
            }
            fn required_permissions(&self, _input: &serde_json::Value) -> Vec<Permission> {
                vec![Permission::ShellExec("git status".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("shell:exec:git*");
        registry.set_permissions(perms);

        registry.register("shell_tool", ShellTool);
        let result = registry.check_tool_permissions("shell_tool", &serde_json::json!({}));
        assert!(result.is_ok());
    }

    #[test]
    fn test_tool_permissions_empty_permission_set_denies_all() {
        let mut registry = ToolRegistry::new();

        struct FsReadTool;
        impl Tool for FsReadTool {
            fn name(&self) -> &str {
                "fs_read"
            }
            fn description(&self) -> &str {
                "Reads files"
            }
            fn required_permissions(&self, _input: &serde_json::Value) -> Vec<Permission> {
                vec![Permission::FsRead("/tmp/test".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let perms = PermissionSet::new();
        registry.set_permissions(perms);

        registry.register("fs_read_tool", FsReadTool);
        let result = registry.check_tool_permissions("fs_read_tool", &serde_json::json!({}));
        assert!(result.is_err());
    }

    #[test]
    fn test_check_nonexistent_tool_permissions() {
        let registry = ToolRegistry::new();
        let result = registry.check_tool_permissions("nonexistent", &serde_json::json!({}));
        assert!(result.is_err());
    }

    #[test]
    fn test_llm_chat_permission() {
        let mut registry = ToolRegistry::new();

        struct LlmChatTool;
        impl Tool for LlmChatTool {
            fn name(&self) -> &str {
                "llm_chat"
            }
            fn description(&self) -> &str {
                "LLM Chat"
            }
            fn required_permissions(&self, _input: &serde_json::Value) -> Vec<Permission> {
                vec![Permission::LlmChat]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("llm:chat");
        registry.set_permissions(perms);

        registry.register("llm_tool", LlmChatTool);
        let result = registry.check_tool_permissions("llm_tool", &serde_json::json!({}));
        assert!(result.is_ok());
    }

    #[test]
    fn test_acp_create_permission() {
        let mut registry = ToolRegistry::new();

        struct AcpCreateTool;
        impl Tool for AcpCreateTool {
            fn name(&self) -> &str {
                "acp_create"
            }
            fn description(&self) -> &str {
                "ACP Create"
            }
            fn required_permissions(&self, _input: &serde_json::Value) -> Vec<Permission> {
                vec![Permission::AcpCreate]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("acp:create");
        registry.set_permissions(perms);

        registry.register("acp_tool", AcpCreateTool);
        let result = registry.check_tool_permissions("acp_tool", &serde_json::json!({}));
        assert!(result.is_ok());
    }

    #[test]
    fn test_mcp_connect_permission() {
        let mut registry = ToolRegistry::new();

        struct McpConnectTool;
        impl Tool for McpConnectTool {
            fn name(&self) -> &str {
                "mcp_connect"
            }
            fn description(&self) -> &str {
                "MCP Connect"
            }
            fn required_permissions(&self, _input: &serde_json::Value) -> Vec<Permission> {
                vec![Permission::McpConnect("trusted-server".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("mcp:connect:trusted-*");
        registry.set_permissions(perms);

        registry.register("mcp_tool", McpConnectTool);
        let result = registry.check_tool_permissions("mcp_tool", &serde_json::json!({}));
        assert!(result.is_ok());
    }

    #[test]
    fn test_deny_takes_priority_over_allow() {
        let mut registry = ToolRegistry::new();

        struct ShellTool;
        impl Tool for ShellTool {
            fn name(&self) -> &str {
                "shell"
            }
            fn description(&self) -> &str {
                "Shell commands"
            }
            fn required_permissions(&self, _input: &serde_json::Value) -> Vec<Permission> {
                vec![Permission::ShellExec("rm -rf /".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("shell:exec:*");
        perms.deny("shell:exec:rm*");
        registry.set_permissions(perms);

        registry.register("shell_tool", ShellTool);
        let result = registry.check_tool_permissions("shell_tool", &serde_json::json!({}));
        assert!(result.is_err());
    }
}
