use rmcp::ErrorData as RmcpError;
use rmcp::handler::client::ClientHandler;
use rmcp::model::{CallToolRequestParams, JsonObject, ServerInfo};
use rmcp::service::{ClientInitializeError, RoleClient, RunningService, ServiceError, ServiceExt};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::child_process::TokioChildProcess;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::Mutex;

/// Summary info for an MCP tool including its schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Value,
}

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

    /// Lists all connected tools with their schema, namespaced as `server__tool`.
    fn list_tools_with_schema<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<McpToolInfo>, McpError>> + Send + 'a>>;

    /// Connects a stdio-transport MCP server.
    fn connect_stdio<'a>(
        &'a self,
        name: String,
        command: String,
        args: Vec<String>,
    ) -> Pin<Box<dyn Future<Output = Result<(), McpError>> + Send + 'a>>;

    /// Connects an HTTP-transport MCP server.
    fn connect_http<'a>(
        &'a self,
        name: String,
        url: String,
        auth_header: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<(), McpError>> + Send + 'a>>;

    /// Disconnects a previously connected MCP server by name.
    fn disconnect<'a>(
        &'a self,
        name: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), McpError>> + Send + 'a>>;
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
    path_override: Option<std::ffi::OsString>,
}

impl McpClientManager {
    pub fn new() -> Self {
        Self { servers: Mutex::new(Vec::new()), path_override: None }
    }

    pub fn with_path(path_override: Option<std::ffi::OsString>) -> Self {
        Self { servers: Mutex::new(Vec::new()), path_override }
    }

    pub async fn server_count(&self) -> usize {
        self.servers.lock().await.len()
    }

    pub async fn list_servers(&self) -> Vec<String> {
        self.servers.lock().await.iter().map(|(name, _)| name.clone()).collect()
    }

    pub async fn get_server_status(&self, name: &str) -> bool {
        self.servers.lock().await.iter().any(|(n, _)| n == name)
    }

    pub async fn get_server_info(&self, name: &str) -> Result<ServerInfo, McpError> {
        let running_service = {
            let servers = self.servers.lock().await;
            servers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, service)| Arc::clone(service))
                .ok_or_else(|| McpError::ServerNotFound(name.to_string()))?
        };

        running_service.peer_info().map(|i| (*i).clone()).ok_or_else(|| {
            McpError::ClientError(format!("Server info not available for '{}'", name))
        })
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
        if let Some(ref path) = self.path_override {
            cmd.env("PATH", path);
        }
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

    /// Gracefully shut down all connected servers.
    pub async fn shutdown(&self) {
        let servers = {
            let mut locked = self.servers.lock().await;
            std::mem::take(&mut *locked)
        };
        for (_name, service) in servers {
            if let Ok(svc) = Arc::try_unwrap(service) {
                let _ = svc.cancel().await;
            }
        }
    }

    pub async fn list_tools(&self) -> Result<Vec<String>, McpError> {
        let mut all_tools = Vec::new();

        let servers = self.servers.lock().await;
        let servers_clone: Vec<McpServerEntry> =
            servers.iter().map(|(name, service)| (name.clone(), Arc::clone(service))).collect();
        drop(servers);

        for (server_name, running_service) in servers_clone {
            match running_service.list_all_tools().await {
                Ok(tools) => {
                    for tool in tools {
                        all_tools.push(format!("{}__{}", server_name, tool.name));
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to list tools for server '{}': {}", server_name, e);
                    continue;
                }
            }
        }

        Ok(all_tools)
    }

    /// Lists all MCP tools with full schema information (name, description, input_schema).
    pub async fn list_tools_with_schema(&self) -> Result<Vec<McpToolInfo>, McpError> {
        let mut all_tools = Vec::new();

        let servers = self.servers.lock().await;
        let servers_clone: Vec<McpServerEntry> =
            servers.iter().map(|(name, service)| (name.clone(), Arc::clone(service))).collect();
        drop(servers);

        for (server_name, running_service) in servers_clone {
            match running_service.list_all_tools().await {
                Ok(tools) => {
                    for tool in tools {
                        all_tools.push(McpToolInfo {
                            name: format!("{}__{}", server_name, tool.name),
                            description: tool.description.as_ref().map(|d| d.to_string()),
                            input_schema: tool.schema_as_json_value(),
                        });
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to list tools for server '{}': {}", server_name, e);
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

        let tools = running_service
            .list_all_tools()
            .await
            .map_err(|e| McpError::ClientError(format!("Failed to list tools: {}", e)))?;

        Ok(tools.into_iter().map(|t| t.name.to_string()).collect())
    }

    pub async fn execute_tool(&self, tool_name: &str, arguments: Value) -> Result<Value, McpError> {
        let (server_name, actual_tool_name) = tool_name.split_once("__").ok_or_else(|| {
            McpError::ToolNotFound(format!(
                "Invalid tool name format: '{}'. Expected 'server_name__tool_name'",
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
        Box::pin(async move { McpClientManager::execute_tool(self, tool_name, arguments).await })
    }

    fn list_tools_with_schema<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<McpToolInfo>, McpError>> + Send + 'a>> {
        Box::pin(async move { McpClientManager::list_tools_with_schema(self).await })
    }

    fn connect_stdio<'a>(
        &'a self,
        name: String,
        command: String,
        args: Vec<String>,
    ) -> Pin<Box<dyn Future<Output = Result<(), McpError>> + Send + 'a>> {
        Box::pin(async move { McpClientManager::add_server_stdio(self, name, command, args).await })
    }

    fn connect_http<'a>(
        &'a self,
        name: String,
        url: String,
        auth_header: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<(), McpError>> + Send + 'a>> {
        Box::pin(
            async move { McpClientManager::add_server_http(self, name, url, auth_header).await },
        )
    }

    fn disconnect<'a>(
        &'a self,
        name: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), McpError>> + Send + 'a>> {
        Box::pin(async move { McpClientManager::remove_server(self, &name).await })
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
            .add_server("test-server".to_string(), "nonexistent-command-xyz".to_string(), vec![])
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_mcp_client_manager_execute_nonexistent() {
        let manager = McpClientManager::new();
        let result = manager.execute_tool("nonexistent-tool", serde_json::json!({})).await;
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
            .add_server("test-server".to_string(), "nonexistent-command-xyz".to_string(), vec![])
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

        let result = manager.execute_tool("invalid-tool-name", serde_json::json!({})).await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), McpError::ToolNotFound(_)));

        let result = manager.execute_tool("server__tool", serde_json::json!({})).await;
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
            .add_server("failing-server".to_string(), "nonexistent-command-xyz".to_string(), vec![])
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
            .add_server("test-server".to_string(), "nonexistent-command-xyz".to_string(), vec![])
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

    const E2E_MCP_SERVER_URL: &str = "http://127.0.0.1:1990";
    const E2E_SERVER_NAME: &str = "e2e-test-server";

    async fn is_server_reachable(url: &str) -> bool {
        let addr = url.trim_start_matches("http://").trim_start_matches("https://");
        tokio::net::TcpStream::connect(addr).await.is_ok()
    }

    macro_rules! e2e_test {
        ($test_name:ident, $body:expr) => {
            #[tokio::test]
            async fn $test_name() {
                if !is_server_reachable(E2E_MCP_SERVER_URL).await {
                    eprintln!(
                        "Skipping E2E test '{}': MCP server at {} is not reachable",
                        stringify!($test_name),
                        E2E_MCP_SERVER_URL
                    );
                    return;
                }
                $body
            }
        };
    }

    async fn setup_manager() -> McpClientManager {
        let manager = McpClientManager::new();
        manager
            .add_server_http(E2E_SERVER_NAME.to_string(), E2E_MCP_SERVER_URL.to_string(), None)
            .await
            .expect("Failed to connect to E2E MCP server");
        manager
    }

    e2e_test!(e2e_initialize_server_info, {
        let manager = setup_manager().await;

        let info =
            manager.get_server_info(E2E_SERVER_NAME).await.expect("Failed to get server info");

        assert!(!info.server_info.name.is_empty(), "server_info.name should not be empty");
        assert!(!info.server_info.version.is_empty(), "server_info.version should not be empty");
    });

    e2e_test!(e2e_list_tools_returns_four_tools, {
        let manager = setup_manager().await;

        let tools = manager.list_server_tools(E2E_SERVER_NAME).await.expect("Failed to list tools");

        assert_eq!(tools.len(), 4, "Expected exactly 4 tools from the server");

        let expected = ["execute_tool", "get_tool", "search_tools", "status"];
        for name in &expected {
            assert!(tools.iter().any(|t| t == *name), "Expected tool '{}' to be present", name);
        }
    });

    e2e_test!(e2e_call_status_tool, {
        let manager = setup_manager().await;

        let result = manager
            .execute_tool(&format!("{}__status", E2E_SERVER_NAME), serde_json::json!({}))
            .await
            .expect("Failed to call status tool");

        let result_str = serde_json::to_string(&result).expect("Failed to serialize result");
        assert!(!result_str.is_empty(), "status tool should return a non-empty result");
    });

    e2e_test!(e2e_call_search_tools, {
        let manager = setup_manager().await;

        let result = manager
            .execute_tool(
                &format!("{}__search_tools", E2E_SERVER_NAME),
                serde_json::json!({ "query": "click" }),
            )
            .await
            .expect("Failed to call search_tools");

        let content_text = result
            .get("content")
            .and_then(|c| c.as_array())
            .and_then(|arr| arr.first())
            .and_then(|item| item.get("text"))
            .and_then(|t| t.as_str())
            .expect("search_tools result should have content text");

        // The live server's registered tool set is environment-dependent (it
        // reflects whatever MCP servers happen to be connected on the machine
        // running this test), so a given query may legitimately match nothing.
        // Accept either a well-formed "results" payload or the documented
        // "no matches" sentinel, but reject anything else (malformed JSON,
        // missing fields).
        if let Ok(parsed) = serde_json::from_str::<Value>(content_text) {
            let results = parsed
                .get("results")
                .and_then(|r| r.as_array())
                .expect("search_tools JSON response should have a 'results' array");
            for entry in results {
                assert!(
                    entry.get("tool_name").and_then(|v| v.as_str()).is_some(),
                    "each search_tools result entry should have a string 'tool_name'"
                );
                assert!(
                    entry.get("server_name").and_then(|v| v.as_str()).is_some(),
                    "each search_tools result entry should have a string 'server_name'"
                );
            }
        } else {
            assert!(
                content_text.to_lowercase().contains("no tools found"),
                "search_tools should return either JSON results or a 'no tools found' message, got: {}",
                content_text
            );
        }
    });

    e2e_test!(e2e_call_get_tool_schema, {
        let manager = setup_manager().await;

        let status_result = manager
            .execute_tool(&format!("{}__status", E2E_SERVER_NAME), serde_json::json!({}))
            .await
            .expect("Failed to call status tool");

        let content_text = status_result
            .get("content")
            .and_then(|c| c.as_array())
            .and_then(|arr| arr.first())
            .and_then(|item| item.get("text"))
            .and_then(|t| t.as_str())
            .expect("status result should have content text");

        let servers: Vec<Value> =
            serde_json::from_str(content_text).expect("status content should be a JSON array");

        let (server_name, tool_name) = servers
            .iter()
            .filter_map(|s| {
                let name = s.get("name")?.as_str()?;
                let status = s.get("status")?.as_str().unwrap_or("");
                if status != "connected" {
                    return None;
                }
                let tools = s.get("tools")?.as_array()?;
                let first_tool = tools.first()?.get("name")?.as_str()?;
                Some((name.to_string(), first_tool.to_string()))
            })
            .next()
            .expect("At least one connected server with tools should exist");

        let result = manager
            .execute_tool(
                &format!("{}__get_tool", E2E_SERVER_NAME),
                serde_json::json!({ "server": server_name, "tool": tool_name }),
            )
            .await
            .expect("Failed to call get_tool");

        let result_str = serde_json::to_string(&result).expect("Failed to serialize result");
        assert!(
            result_str.contains(&tool_name),
            "get_tool result should reference '{}'",
            tool_name
        );
    });

    e2e_test!(e2e_call_execute_tool, {
        let manager = setup_manager().await;

        let status_result = manager
            .execute_tool(&format!("{}__status", E2E_SERVER_NAME), serde_json::json!({}))
            .await
            .expect("Failed to call status tool");

        let content_text = status_result
            .get("content")
            .and_then(|c| c.as_array())
            .and_then(|arr| arr.first())
            .and_then(|item| item.get("text"))
            .and_then(|t| t.as_str())
            .expect("status result should have content text");

        let servers: Vec<Value> =
            serde_json::from_str(content_text).expect("status content should be a JSON array");

        let (server_name, tool_name) = servers
            .iter()
            .filter_map(|s| {
                let name = s.get("name")?.as_str()?;
                let status = s.get("status")?.as_str().unwrap_or("");
                if status != "connected" {
                    return None;
                }
                let tools = s.get("tools")?.as_array()?;
                let first_tool = tools.first()?.get("name")?.as_str()?;
                Some((name.to_string(), first_tool.to_string()))
            })
            .next()
            .expect("At least one connected server with tools should exist");

        let result = manager
            .execute_tool(
                &format!("{}__execute_tool", E2E_SERVER_NAME),
                serde_json::json!({ "server": server_name, "tool": tool_name }),
            )
            .await;

        if let Ok(val) = result {
            let result_str = serde_json::to_string(&val).expect("Failed to serialize result");
            assert!(!result_str.is_empty(), "execute_tool should return a non-empty result");
        }
    });

    e2e_test!(e2e_call_nonexistent_tool_returns_error, {
        let manager = setup_manager().await;

        let result = manager
            .execute_tool(
                &format!("{}__nonexistent_tool_xyz", E2E_SERVER_NAME),
                serde_json::json!({}),
            )
            .await;

        match result {
            Err(_) => {}
            Ok(val) => {
                let is_error = val.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false);
                assert!(
                    is_error,
                    "Calling a nonexistent tool should either return an error or a response with is_error=true, got: {:?}",
                    val
                );
            }
        }
    });
}
