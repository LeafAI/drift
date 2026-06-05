//! MCP (Model Context Protocol) bindings for Drift Script.
//!
//! Provides script access to MCP client functionality including server
//! connections, tool listing, and tool execution.

use std::collections::HashMap;
use std::sync::Arc;

use drift_script::{BindingProvider, Environment};
use drift_script::value::{DriftValue, NativeFn};
use drift_tools::McpClientManager;

/// MCP binding provider that wraps MCP client manager functionality.
#[derive(Clone)]
pub struct McpBinding {
    manager: Arc<McpClientManager>,
    mock_tools: Option<Arc<HashMap<String, NativeFn>>>,
}

impl McpBinding {
    /// Creates a new McpBinding with a new MCP client manager.
    pub fn new() -> Self {
        Self {
            manager: Arc::new(McpClientManager::new()),
            mock_tools: None,
        }
    }

    /// Creates a new McpBinding with an existing MCP client manager.
    pub fn with_manager(manager: McpClientManager) -> Self {
        Self {
            manager: Arc::new(manager),
            mock_tools: None,
        }
    }

    /// Creates a new McpBinding with a shared MCP client manager.
    pub fn with_shared(manager: Arc<McpClientManager>) -> Self {
        Self {
            manager,
            mock_tools: None,
        }
    }

    /// Creates a new McpBinding with mock tools for testing.
    ///
    /// Mock tools are directly accessible as `mcp.tool_name()` in scripts.
    pub fn with_mock_tools(tools: Vec<(String, NativeFn)>) -> Self {
        let mut tool_map = HashMap::new();
        for (name, handler) in tools {
            tool_map.insert(name, handler);
        }
        Self {
            manager: Arc::new(McpClientManager::new()),
            mock_tools: Some(Arc::new(tool_map)),
        }
    }

    /// Returns a reference to the mock tools, if configured.
    pub fn mock_tools(&self) -> Option<&Arc<HashMap<String, NativeFn>>> {
        self.mock_tools.as_ref()
    }

    /// Returns a reference to the shared MCP client manager.
    pub fn manager(&self) -> &Arc<McpClientManager> {
        &self.manager
    }

    /// Creates a `connect` native function that connects to an MCP server.
    fn connect_fn(&self) -> NativeFn {
        let manager = Arc::clone(&self.manager);
        Arc::new(move |args| {
            let manager = Arc::clone(&manager);
            Box::pin(async move {
                let name = args
                    .first()
                    .and_then(extract_string)
                    .unwrap_or_default();

                if name.is_empty() {
                    return make_error("Server name is required");
                }

                let result = if args.len() >= 3 {
                    let command = args
                        .get(1)
                        .and_then(extract_string)
                        .unwrap_or_default();
                    let args_list = args
                        .get(2)
                        .and_then(extract_string_array)
                        .unwrap_or_default();
                    manager
                        .add_server_stdio(name.clone(), command, args_list)
                        .await
                } else if args.len() >= 2 {
                    let url = args
                        .get(1)
                        .and_then(extract_string)
                        .unwrap_or_default();
                    let auth_header = args.get(2).and_then(extract_string);
                    manager
                        .add_server_http(name.clone(), url, auth_header)
                        .await
                } else {
                    return make_error("Connect requires at least 2 arguments: name and (command or url)");
                };

                match result {
                    Ok(_) => {
                        let mut obj = HashMap::new();
                        obj.insert("success".to_string(), DriftValue::Bool(true));
                        obj.insert(
                            "server".to_string(),
                            DriftValue::String(Arc::new(name)),
                        );
                        DriftValue::Object(obj)
                    }
                    Err(e) => make_error(&e.to_string()),
                }
            })
        })
    }

    /// Creates a `disconnect` native function that disconnects from an MCP server.
    fn disconnect_fn(&self) -> NativeFn {
        let manager = Arc::clone(&self.manager);
        Arc::new(move |args| {
            let manager = Arc::clone(&manager);
            Box::pin(async move {
                let name = args
                    .first()
                    .and_then(extract_string)
                    .unwrap_or_default();

                if name.is_empty() {
                    return make_error("Server name is required");
                }

                match manager.remove_server(&name).await {
                    Ok(_) => {
                        let mut obj = HashMap::new();
                        obj.insert("success".to_string(), DriftValue::Bool(true));
                        obj.insert(
                            "server".to_string(),
                            DriftValue::String(Arc::new(name)),
                        );
                        DriftValue::Object(obj)
                    }
                    Err(e) => make_error(&e.to_string()),
                }
            })
        })
    }

    /// Creates a `disconnectAll` native function that disconnects from all MCP servers.
    fn disconnect_all_fn(&self) -> NativeFn {
        let manager = Arc::clone(&self.manager);
        Arc::new(move |_args| {
            let manager = Arc::clone(&manager);
            Box::pin(async move {
                let servers = manager.list_servers().await;
                let mut count = 0;

                for server in &servers {
                    if manager.remove_server(server).await.is_ok() {
                        count += 1;
                    }
                }

                let mut obj = HashMap::new();
                obj.insert("success".to_string(), DriftValue::Bool(true));
                obj.insert("disconnected".to_string(), DriftValue::Number(count as f64));
                obj.insert(
                    "total".to_string(),
                    DriftValue::Number(servers.len() as f64),
                );
                DriftValue::Object(obj)
            })
        })
    }

    /// Creates a `tools` native function that lists all available MCP tools.
    /// When `detailed` is true, returns full schema objects instead of just names.
    fn tools_fn(&self) -> NativeFn {
        let manager = Arc::clone(&self.manager);
        let mock_tools = self.mock_tools.clone();
        Arc::new(move |args| {
            let manager = Arc::clone(&manager);
            let mock_tools = mock_tools.clone();
            Box::pin(async move {
                let detailed = args
                    .first()
                    .and_then(|v| match v {
                        DriftValue::Bool(b) => Some(*b),
                        _ => None,
                    })
                    .unwrap_or(false);

                if detailed {
                    let mut result = Vec::new();

                    if let Some(mock) = &mock_tools {
                        for name in mock.keys() {
                            let mut obj = HashMap::new();
                            obj.insert(
                                "name".to_string(),
                                DriftValue::String(Arc::new(format!("mock::{}", name))),
                            );
                            obj.insert("description".to_string(), DriftValue::Null);
                            obj.insert("inputSchema".to_string(), DriftValue::Null);
                            result.push(DriftValue::Object(obj));
                        }
                    }

                    match manager.list_tools_with_schema().await {
                        Ok(tools) => {
                            for tool in tools {
                                let mut obj = HashMap::new();
                                obj.insert(
                                    "name".to_string(),
                                    DriftValue::String(Arc::new(tool.name)),
                                );
                                obj.insert(
                                    "description".to_string(),
                                    match tool.description {
                                        Some(d) => DriftValue::String(Arc::new(d)),
                                        None => DriftValue::Null,
                                    },
                                );
                                obj.insert(
                                    "inputSchema".to_string(),
                                    json_to_drift_value(&tool.input_schema),
                                );
                                result.push(DriftValue::Object(obj));
                            }
                            DriftValue::Array(result)
                        }
                        Err(e) => {
                            if !result.is_empty() {
                                DriftValue::Array(result)
                            } else {
                                make_error(&e.to_string())
                            }
                        }
                    }
                } else {
                    let mut all_tools = Vec::new();

                    if let Some(mock) = &mock_tools {
                        for name in mock.keys() {
                            all_tools.push(format!("mock::{}", name));
                        }
                    }

                    match manager.list_tools().await {
                        Ok(tools) => {
                            all_tools.extend(tools);
                            let tool_values: Vec<DriftValue> = all_tools
                                .into_iter()
                                .map(|t| DriftValue::String(Arc::new(t)))
                                .collect();
                            DriftValue::Array(tool_values)
                        }
                        Err(e) => {
                            if !all_tools.is_empty() {
                                let tool_values: Vec<DriftValue> = all_tools
                                    .into_iter()
                                    .map(|t| DriftValue::String(Arc::new(t)))
                                    .collect();
                                DriftValue::Array(tool_values)
                            } else {
                                make_error(&e.to_string())
                            }
                        }
                    }
                }
            })
        })
    }

    /// Creates a `call` native function that calls an MCP tool.
    fn call_fn(&self) -> NativeFn {
        let manager = Arc::clone(&self.manager);
        let mock_tools = self.mock_tools.clone();
        Arc::new(move |args| {
            let manager = Arc::clone(&manager);
            let mock_tools = mock_tools.clone();
            Box::pin(async move {
                let tool_name = args
                    .first()
                    .and_then(extract_string)
                    .unwrap_or_default();

                if tool_name.is_empty() {
                    return make_error("Tool name is required (format: server__tool)");
                }

                let arguments = args
                    .get(1)
                    .cloned()
                    .unwrap_or(DriftValue::Null);

                if let Some(mock) = &mock_tools {
                    if let Some((_, actual_name)) = tool_name.split_once("__")
                        && let Some(handler) = mock.get(actual_name) {
                            return handler(vec![arguments]).await;
                    }
                    if let Some(handler) = mock.get(&tool_name) {
                        return handler(vec![arguments]).await;
                    }
                }

                let arguments_json = drift_value_to_json(&arguments);
                match manager.execute_tool(&tool_name, arguments_json).await {
                    Ok(result) => {
                        let mut obj = HashMap::new();
                        obj.insert("success".to_string(), DriftValue::Bool(true));
                        obj.insert("result".to_string(), json_to_drift_value(&result));
                        DriftValue::Object(obj)
                    }
                    Err(e) => make_error(&e.to_string()),
                }
            })
        })
    }

    /// Creates a `listServers` native function that lists all connected MCP servers.
    fn list_servers_fn(&self) -> NativeFn {
        let manager = Arc::clone(&self.manager);
        Arc::new(move |_args| {
            let manager = Arc::clone(&manager);
            Box::pin(async move {
                let servers = manager.list_servers().await;
                let server_values: Vec<DriftValue> = servers
                    .into_iter()
                    .map(|s| DriftValue::String(Arc::new(s)))
                    .collect();
                DriftValue::Array(server_values)
            })
        })
    }
}

impl Default for McpBinding {
    fn default() -> Self {
        Self::new()
    }
}

impl BindingProvider for McpBinding {
    fn name(&self) -> &str {
        "mcp"
    }

    fn inject(&self, env: &Arc<Environment>) {
        let mut mcp_obj = HashMap::new();
        mcp_obj.insert(
            "connect".to_string(),
            DriftValue::NativeFunction(self.connect_fn()),
        );
        mcp_obj.insert(
            "disconnect".to_string(),
            DriftValue::NativeFunction(self.disconnect_fn()),
        );
        mcp_obj.insert(
            "disconnectAll".to_string(),
            DriftValue::NativeFunction(self.disconnect_all_fn()),
        );
        mcp_obj.insert(
            "tools".to_string(),
            DriftValue::NativeFunction(self.tools_fn()),
        );
        mcp_obj.insert(
            "call".to_string(),
            DriftValue::NativeFunction(self.call_fn()),
        );
        mcp_obj.insert(
            "listServers".to_string(),
            DriftValue::NativeFunction(self.list_servers_fn()),
        );

        if let Some(mock_tools) = &self.mock_tools {
            for (name, handler) in mock_tools.as_ref() {
                mcp_obj.insert(
                    name.clone(),
                    DriftValue::NativeFunction(handler.clone()),
                );
            }
        }

        env.define_const("mcp".to_string(), DriftValue::Object(mcp_obj));
    }
}

/// Extracts a string from a `DriftValue`.
pub fn extract_string(v: &DriftValue) -> Option<String> {
    match v {
        DriftValue::String(s) => Some(s.as_ref().clone()),
        _ => None,
    }
}

/// Extracts a string array from a `DriftValue`.
pub fn extract_string_array(v: &DriftValue) -> Option<Vec<String>> {
    match v {
        DriftValue::Array(arr) => {
            let mut result = Vec::new();
            for item in arr {
                if let Some(s) = extract_string(item) {
                    result.push(s);
                }
            }
            Some(result)
        }
        _ => None,
    }
}

/// Converts a `DriftValue` to a `serde_json::Value`.
pub fn drift_value_to_json(v: &DriftValue) -> serde_json::Value {
    match v {
        DriftValue::Null | DriftValue::Undefined => serde_json::Value::Null,
        DriftValue::Bool(b) => serde_json::Value::Bool(*b),
        DriftValue::Number(n) => {
            let i = *n as i64;
            if (i as f64 - *n).abs() < f64::EPSILON {
                serde_json::Value::Number(serde_json::Number::from(i))
            } else {
                serde_json::Number::from_f64(*n)
                    .map(serde_json::Value::Number)
                    .unwrap_or(serde_json::Value::Null)
            }
        }
        DriftValue::String(s) => serde_json::Value::String(s.as_ref().clone()),
        DriftValue::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(drift_value_to_json).collect())
        }
        DriftValue::Object(obj) => {
            let mut map = serde_json::Map::new();
            for (k, v) in obj {
                map.insert(k.clone(), drift_value_to_json(v));
            }
            serde_json::Value::Object(map)
        }
        _ => serde_json::Value::Null,
    }
}

/// Converts a `serde_json::Value` to a `DriftValue`.
pub fn json_to_drift_value(v: &serde_json::Value) -> DriftValue {
    match v {
        serde_json::Value::Null => DriftValue::Null,
        serde_json::Value::Bool(b) => DriftValue::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                DriftValue::Number(i as f64)
            } else if let Some(f) = n.as_f64() {
                DriftValue::Number(f)
            } else {
                DriftValue::Null
            }
        }
        serde_json::Value::String(s) => DriftValue::String(Arc::new(s.clone())),
        serde_json::Value::Array(arr) => {
            DriftValue::Array(arr.iter().map(json_to_drift_value).collect())
        }
        serde_json::Value::Object(obj) => {
            let mut map = HashMap::new();
            for (k, v) in obj {
                map.insert(k.clone(), json_to_drift_value(v));
            }
            DriftValue::Object(map)
        }
    }
}

/// Creates an error `DriftValue` object with the given message.
pub fn make_error(message: &str) -> DriftValue {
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

    #[tokio::test]
    async fn test_mcp_binding_name() {
        let binding = McpBinding::new();
        assert_eq!(binding.name(), "mcp");
    }

    #[tokio::test]
    async fn test_mcp_inject_creates_binding() {
        let binding = McpBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let mcp = env.get("mcp");
        assert!(mcp.is_some());
        assert!(matches!(mcp.unwrap(), DriftValue::Object(_)));
    }

    #[tokio::test]
    async fn test_mcp_list_servers_empty() {
        let binding = McpBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let list_fn = env.get("mcp").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("listServers").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = list_fn.unwrap() {
            let result = f(vec![]).await;
            match result {
                DriftValue::Array(arr) => {
                    assert_eq!(arr.len(), 0);
                }
                _ => panic!("Expected Array result"),
            }
        }
    }

    #[tokio::test]
    async fn test_mcp_list_tools_empty() {
        let binding = McpBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let list_fn = env.get("mcp").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("tools").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = list_fn.unwrap() {
            let result = f(vec![]).await;
            match result {
                DriftValue::Array(arr) => {
                    assert_eq!(arr.len(), 0);
                }
                _ => panic!("Expected Array result"),
            }
        }
    }

    #[tokio::test]
    async fn test_mcp_disconnect_nonexistent() {
        let binding = McpBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let disconnect_fn = env.get("mcp").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("disconnect").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = disconnect_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new(
                "nonexistent".to_string(),
            ))])
            .await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Bool(success) = obj.get("success").unwrap() {
                        assert!(!success);
                    }
                    assert!(obj.contains_key("error"));
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_mcp_disconnect_all_empty() {
        let binding = McpBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let disconnect_all_fn = env.get("mcp").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("disconnectAll").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = disconnect_all_fn.unwrap() {
            let result = f(vec![]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Bool(success) = obj.get("success").unwrap() {
                        assert!(success);
                    }
                    if let DriftValue::Number(disconnected) = obj.get("disconnected").unwrap() {
                        assert_eq!(*disconnected, 0.0);
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_mcp_call_invalid_format() {
        let binding = McpBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let call_fn = env.get("mcp").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("call").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = call_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new(
                "invalid-tool-name".to_string(),
            ))])
            .await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Bool(success) = obj.get("success").unwrap() {
                        assert!(!success);
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_mcp_connect_missing_args() {
        let binding = McpBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let connect_fn = env.get("mcp").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("connect").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = connect_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new("test".to_string()))]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Bool(success) = obj.get("success").unwrap() {
                        assert!(!success);
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_mcp_default_implementation() {
        let binding = McpBinding::default();
        assert_eq!(binding.name(), "mcp");
    }

    #[test]
    fn test_drift_value_to_json_null() {
        let result = drift_value_to_json(&DriftValue::Null);
        assert!(result.is_null());
    }

    #[test]
    fn test_drift_value_to_json_primitives() {
        assert_eq!(drift_value_to_json(&DriftValue::Bool(true)), serde_json::json!(true));
        assert_eq!(drift_value_to_json(&DriftValue::Number(42.0)), serde_json::json!(42));
        assert_eq!(
            drift_value_to_json(&DriftValue::String(Arc::new("hello".to_string()))),
            serde_json::json!("hello")
        );
    }

    #[test]
    fn test_json_to_drift_value_primitives() {
        assert!(matches!(json_to_drift_value(&serde_json::json!(null)), DriftValue::Null));
        assert!(matches!(json_to_drift_value(&serde_json::json!(true)), DriftValue::Bool(true)));
        assert!(matches!(json_to_drift_value(&serde_json::json!(42)), DriftValue::Number(42.0)));
        match json_to_drift_value(&serde_json::json!("hello")) {
            DriftValue::String(s) => assert_eq!(s.as_ref(), "hello"),
            _ => panic!("Expected String"),
        }
    }

    #[tokio::test]
    async fn test_mcp_tools_detailed_empty() {
        let binding = McpBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let tools_fn = env.get("mcp").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("tools").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = tools_fn.unwrap() {
            let result = f(vec![DriftValue::Bool(true)]).await;
            // With no MCP servers connected, `list_tools_with_schema` returns an empty Vec
            if let DriftValue::Array(arr) = result {
                assert_eq!(arr.len(), 0);
            } else {
                panic!("Expected empty array, got {:?}", result);
            }
        }
    }
}
