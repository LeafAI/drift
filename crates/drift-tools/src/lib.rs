//! Drift Tools - ACP Compatible Built-in Tools
//!
//! Collection of 25+ ACP-compatible built-in tools for the Drift AI Agent framework.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub trait Tool: Sync + Send {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "additionalProperties": true
        })).unwrap_or_else(|_| serde_json::from_value(serde_json::json!(true)).unwrap())
    }
    fn execute(&self, input: &serde_json::Value) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>>;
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
pub use mcp_client::{McpClientManager, McpClientProvider, McpError};
pub use mcp_config::{McpConfigError, McpConfigSource, McpServerConfig, McpServerWithSource, McpServersConfig, McpTransport};
pub use tools::directory::{DirectoryCreateTool, DirectoryListTool};
pub use tools::file::{FileGrepTool, FileInfoTool, FileReadTool, FileSearchTool, FileWriteTool};
pub use tools::file_ops::{FileAppendTool, FileCopyTool, FileDeleteTool, FileEditTool, FileExistsTool, FileGlobTool, FileMoveTool};
pub use tools::shell::ShellExecTool;
pub use tools::web::{WebDownloadTool, WebFetchTool};

#[derive(Default)]
pub struct ToolRegistry {
    tools: std::collections::HashMap<String, Box<dyn Tool + Sync + Send>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: std::collections::HashMap::new(),
        }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tool_registry_register_and_get() {
        let mut registry = ToolRegistry::new();
        
        struct MockTool;
        impl Tool for MockTool {
            fn name(&self) -> &str { "mock" }
            fn description(&self) -> &str { "A mock tool" }
            fn execute(&self, _input: &serde_json::Value) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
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
            fn name(&self) -> &str { "mock1" }
            fn description(&self) -> &str { "Mock 1" }
            fn execute(&self, _input: &serde_json::Value) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("result"))
            }
        }
        
        struct MockTool2;
        impl Tool for MockTool2 {
            fn name(&self) -> &str { "mock2" }
            fn description(&self) -> &str { "Mock 2" }
            fn execute(&self, _input: &serde_json::Value) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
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
            fn name(&self) -> &str { "mock" }
            fn description(&self) -> &str { "A mock tool" }
            fn execute(&self, _input: &serde_json::Value) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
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
}