use rmcp::handler::client::ClientHandler;
use rmcp::model::{CallToolRequestParams, JsonObject};
use rmcp::service::{ClientInitializeError, RoleClient, RunningService, ServiceError, ServiceExt};
use rmcp::transport::child_process::TokioChildProcess;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::ErrorData as RmcpError;
use serde_json::Value;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::Mutex;

#[derive(Error, Debug)]
pub enum McpError {
    #[error("Server not found: {0}")]
    ServerNotFound(String),

    #[error("Duplicate server name: {0}")]
    DuplicateServer(String),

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

pub trait McpClientProvider: Send + Sync {
    fn execute_tool<'a>(
        &'a self,
        tool_name: &'a str,
        arguments: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<serde_json::Value, McpError>> + Send + 'a>>;
}

#[derive(Clone)]
struct DriftClientHandler;

impl fmt::Debug for DriftClientHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriftClientHandler").finish()
    }
}

impl ClientHandler for DriftClientHandler {}

type McpRunningService = RunningService<RoleClient, DriftClientHandler>;
type McpServerEntry = (String, Arc<McpRunningService>);

pub struct McpClientManager {
    servers: Mutex<Vec<McpServerEntry>>,
}

impl McpClientManager {
    pub fn new() -> Self {
        Self {
            servers: Mutex::new(Vec::new()),
        }
    }

    pub async fn server_count(&self) -> usize {
        self.servers.lock().await.len()
    }

    pub async fn list_servers(&self) -> Vec<String> {
        self.servers
            .lock()
            .await
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub async fn get_server_status(&self, name: &str) -> bool {
        self.servers
            .lock()
            .await
            .iter()
            .any(|(n, _)| n == name)
    }

    pub async fn add_server(
        &self,
        name: String,
        command: String,
        args: Vec<String>,
    ) -> Result<(), McpError> {
        self.add_server_stdio(name, command, args).await
    }

    pub async fn add_server_stdio(
        &self,
        name: String,
        command: String,
        args: Vec<String>,
    ) -> Result<(), McpError> {
        {
            let servers = self.servers.lock().await;
            if servers.iter().any(|(n, _)| *n == name) {
                return Err(McpError::DuplicateServer(name));
            }
        }

        let mut cmd = tokio::process::Command::new(command);
        cmd.args(args);
        let child = TokioChildProcess::new(cmd)?;
        let handler = DriftClientHandler;
        let running_service = handler.serve(child).await?;

        let mut servers = self.servers.lock().await;
        servers.push((name, Arc::new(running_service)));
        Ok(())
    }

    pub async fn add_server_http(
        &self,
        name: String,
        url: String,
        auth_header: Option<String>,
    ) -> Result<(), McpError> {
        {
            let servers = self.servers.lock().await;
            if servers.iter().any(|(n, _)| *n == name) {
                return Err(McpError::DuplicateServer(name));
            }
        }

        let mut config = StreamableHttpClientTransportConfig::with_uri(url);
        if let Some(header) = auth_header {
            config = config.auth_header(header);
        }
        let transport = StreamableHttpClientTransport::from_config(config);
        let handler = DriftClientHandler;
        let running_service = handler.serve(transport).await?;

        let mut servers = self.servers.lock().await;
        servers.push((name, Arc::new(running_service)));
        Ok(())
    }


    pub async fn remove_server(&self, name: &str) -> Result<(), McpError> {
        let mut servers = self.servers.lock().await;
        let index = servers
            .iter()
            .position(|(server_name, _)| server_name == name)
            .ok_or_else(|| McpError::ServerNotFound(name.to_string()))?;
        servers.remove(index);
        Ok(())
    }

    pub async fn list_tools(&self) -> Result<Vec<String>, McpError> {
        let mut all_tools = Vec::new();

        let servers = self.servers.lock().await;
        let servers_clone: Vec<McpServerEntry> = servers
            .iter()
            .map(|(name, service)| (name.clone(), Arc::clone(service)))
            .collect();
        drop(servers);

        for (server_name, running_service) in servers_clone {
            match running_service.list_all_tools().await {
                Ok(tools) => {
                    for tool in tools {
                        all_tools.push(format!("{}::{}", server_name, tool.name));
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to list tools for server '{}': {}",
                        server_name,
                        e
                    );
                    continue;
                }
            }
        }

        Ok(all_tools)
    }

    pub async fn list_server_tools(&self, server_name: &str) -> Result<Vec<String>, McpError> {
        let running_service = {
            let servers = self.servers.lock().await;
            servers
                .iter()
                .find(|(name, _)| name == server_name)
                .map(|(_, service)| Arc::clone(service))
                .ok_or_else(|| McpError::ServerNotFound(server_name.to_string()))?
        };

        let tools = running_service.list_all_tools().await.map_err(|e| {
            McpError::ClientError(format!("Failed to list tools: {}", e))
        })?;

        Ok(tools.into_iter().map(|t| t.name.to_string()).collect())
    }

    pub async fn execute_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, McpError> {
        let (server_name, actual_tool_name) = tool_name
            .split_once("::")
            .ok_or_else(|| {
                McpError::ToolNotFound(format!(
                    "Invalid tool name format: '{}'. Expected 'server_name::tool_name'",
                    tool_name
                ))
            })?;

        let running_service = {
            let servers = self.servers.lock().await;
            servers
                .iter()
                .find(|(name, _)| name == server_name)
                .map(|(_, service)| Arc::clone(service))
                .ok_or_else(|| McpError::ServerNotFound(server_name.to_string()))?
        };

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

        let mut params = CallToolRequestParams::new(actual_tool_name.to_string());
        if let Some(args) = args_map {
            params = params.with_arguments(args);
        }

        let result = running_service.call_tool(params).await?;
        Ok(serde_json::to_value(result)?)
    }
}

impl Default for McpClientManager {
    fn default() -> Self {
        Self::new()
    }
}

impl McpClientProvider for McpClientManager {
    fn execute_tool<'a>(
        &'a self,
        tool_name: &'a str,
        arguments: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<serde_json::Value, McpError>> + Send + 'a>> {
        Box::pin(async move {
            McpClientManager::execute_tool(self, tool_name, arguments).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_mcp_client_manager_new() {
        let manager = McpClientManager::new();
        assert!(manager.servers.lock().await.is_empty());
    }

    #[tokio::test]
    async fn test_mcp_client_manager_server_count() {
        let manager = McpClientManager::new();
        assert_eq!(manager.server_count().await, 0);
    }

    #[tokio::test]
    async fn test_mcp_client_manager_add_server_failure() {
        let manager = McpClientManager::new();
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

    #[tokio::test]
    async fn test_mcp_client_manager_default() {
        let manager = McpClientManager::default();
        assert!(manager.servers.lock().await.is_empty());
    }

    #[tokio::test]
    async fn test_mcp_client_manager_arc_compatible() {
        use std::sync::Arc;
        let manager = Arc::new(McpClientManager::new());
        let manager_clone = Arc::clone(&manager);

        let result = manager_clone
            .add_server(
                "test-server".to_string(),
                "nonexistent-command-xyz".to_string(),
                vec![],
            )
            .await;
        assert!(result.is_err());

        let tools = manager.list_tools().await.unwrap();
        assert!(tools.is_empty());
    }

    #[tokio::test]
    async fn test_mcp_namespaced_tool_list() {
        let manager = McpClientManager::new();

        let tools = manager.list_tools().await.unwrap();
        assert!(tools.is_empty());

        let result = manager
            .execute_tool("invalid-tool-name", serde_json::json!({}))
            .await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), McpError::ToolNotFound(_)));

        let result = manager
            .execute_tool("server::tool", serde_json::json!({}))
            .await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), McpError::ServerNotFound(_)));
    }

    #[tokio::test]
    async fn test_mcp_server_failure_isolated() {
        use std::sync::Arc;

        let manager = Arc::new(McpClientManager::new());
        let manager_clone = Arc::clone(&manager);

        let tools = manager.list_tools().await.unwrap();
        assert!(tools.is_empty());

        let _ = manager_clone
            .add_server(
                "failing-server".to_string(),
                "nonexistent-command-xyz".to_string(),
                vec![],
            )
            .await;

        let tools = manager.list_tools().await.unwrap();
        assert!(tools.is_empty());

        let tools2 = manager.list_tools().await.unwrap();
        assert!(tools2.is_empty());
    }

    #[tokio::test]
    async fn test_remove_server_not_found() {
        let manager = McpClientManager::new();
        let result = manager.remove_server("nonexistent-server").await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            McpError::ServerNotFound(name) if name == "nonexistent-server"
        ));
    }

    #[tokio::test]
    async fn test_remove_server_after_failed_add() {
        let manager = McpClientManager::new();

        let _ = manager
            .add_server(
                "test-server".to_string(),
                "nonexistent-command-xyz".to_string(),
                vec![],
            )
            .await;

        let result = manager.remove_server("test-server").await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            McpError::ServerNotFound(name) if name == "test-server"
        ));

        assert!(manager.servers.lock().await.is_empty());
    }

    #[tokio::test]
    async fn test_list_servers_empty() {
        let manager = McpClientManager::new();
        assert!(manager.list_servers().await.is_empty());
    }

    #[tokio::test]
    async fn test_get_server_status_false() {
        let manager = McpClientManager::new();
        assert!(!manager.get_server_status("nonexistent").await);
    }

    #[test]
    fn test_duplicate_server_error_display() {
        let err = McpError::DuplicateServer("test-srv".to_string());
        assert_eq!(err.to_string(), "Duplicate server name: test-srv");
    }

    #[test]
    fn test_duplicate_server_error_is_error() {
        let err: Box<dyn std::error::Error> = McpError::DuplicateServer("dup".to_string()).into();
        assert!(err.to_string().contains("dup"));
    }
}
