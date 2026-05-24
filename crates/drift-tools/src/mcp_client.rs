use rmcp::handler::client::ClientHandler;
use rmcp::model::{CallToolRequestParams, JsonObject};
use rmcp::service::{ClientInitializeError, RoleClient, RunningService, ServiceError, ServiceExt};
use rmcp::transport::child_process::TokioChildProcess;
use rmcp::ErrorData as RmcpError;
use serde_json::Value;
use std::fmt;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum McpError {
    #[error("Server not found: {0}")]
    ServerNotFound(String),

    #[error("Tool not found: {0}")]
    ToolNotFound(String),

    #[error("MCP client error: {0}")]
    ClientError(String),

    #[error("JSON serialization error: {0}")]
    JsonError(#[from] serde_json::Error),

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("MCP initialization error: {0}")]
    InitializationError(String),

    #[error("MCP service error: {0}")]
    ServiceError(String),
}

impl From<RmcpError> for McpError {
    fn from(err: RmcpError) -> Self {
        McpError::ClientError(err.to_string())
    }
}

impl From<ClientInitializeError> for McpError {
    fn from(err: ClientInitializeError) -> Self {
        McpError::InitializationError(err.to_string())
    }
}

impl From<ServiceError> for McpError {
    fn from(err: ServiceError) -> Self {
        McpError::ServiceError(err.to_string())
    }
}

#[derive(Clone)]
struct DriftClientHandler;

impl fmt::Debug for DriftClientHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriftClientHandler").finish()
    }
}

impl ClientHandler for DriftClientHandler {}

pub struct McpClientManager {
    servers: Vec<(String, RunningService<RoleClient, DriftClientHandler>)>,
}

impl McpClientManager {
    pub fn new() -> Self {
        Self { servers: Vec::new() }
    }

    pub async fn add_server(
        &mut self,
        name: String,
        command: String,
        args: Vec<String>,
    ) -> Result<(), McpError> {
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(args);
        let child = TokioChildProcess::new(cmd)?;
        let handler = DriftClientHandler;
        let running_service = handler.serve(child).await?;

        self.servers.push((name, running_service));
        Ok(())
    }

    pub async fn list_tools(&self) -> Result<Vec<String>, McpError> {
        let mut all_tools = Vec::new();

        for (_, running_service) in &self.servers {
            let tools = running_service.list_all_tools().await?;
            for tool in tools {
                all_tools.push(tool.name.to_string());
            }
        }

        Ok(all_tools)
    }

    pub async fn execute_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, McpError> {
        let args_map = if arguments.is_object() {
            match arguments {
                Value::Object(map) => {
                    let mut json_obj = JsonObject::new();
                    for (k, v) in map {
                        json_obj.insert(k, v);
                    }
                    Some(json_obj)
                }
                _ => None,
            }
        } else {
            None
        };

        for (_, running_service) in &self.servers {
            let tools = running_service.list_all_tools().await?;

            if tools.iter().any(|t| t.name == tool_name) {
                let mut params = CallToolRequestParams::new(tool_name.to_string());
                if let Some(args) = args_map {
                    params = params.with_arguments(args);
                }

                let result = running_service.call_tool(params).await?;
                return Ok(serde_json::to_value(result)?);
            }
        }

        Err(McpError::ToolNotFound(tool_name.to_string()))
    }
}

impl Default for McpClientManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mcp_client_manager_new() {
        let manager = McpClientManager::new();
        assert!(manager.servers.is_empty());
    }

    #[tokio::test]
    async fn test_mcp_client_manager_add_server_failure() {
        let mut manager = McpClientManager::new();
        let result = manager
            .add_server(
                "test-server".to_string(),
                "nonexistent-command-xyz".to_string(),
                vec![],
            )
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_mcp_client_manager_execute_nonexistent() {
        let manager = McpClientManager::new();
        let result = manager
            .execute_tool("nonexistent-tool", serde_json::json!({}))
            .await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), McpError::ToolNotFound(_)));
    }

    #[tokio::test]
    async fn test_mcp_client_manager_list_empty() {
        let manager = McpClientManager::new();
        let tools = manager.list_tools().await.unwrap();
        assert!(tools.is_empty());
    }

    #[test]
    fn test_mcp_client_manager_default() {
        let manager = McpClientManager::default();
        assert!(manager.servers.is_empty());
    }
}
