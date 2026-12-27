use super::*;

// ========================================================================
// ShellCommand Step Tests
// ========================================================================

#[tokio::test]
async fn test_shell_command_echo_stdout() {
    let step = drift_core::workflow::Step {
        id: "shell_echo".to_string(),
        step_type: StepType::ShellCommand,
        config: serde_json::json!({
            "command": "echo",
            "args": ["hello", "world"]
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_shell_command(&step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert!(output.text.contains("hello world"));
    assert_eq!(output.data["exit_code"], 0);
}

#[tokio::test]
async fn test_shell_command_failure_captures_stderr() {
    let step = drift_core::workflow::Step {
        id: "shell_fail".to_string(),
        step_type: StepType::ShellCommand,
        config: serde_json::json!({
            "command": "sh",
            "args": ["-c", "echo error msg >&2 && exit 1"]
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_shell_command(&step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(!output.success);
    assert!(output.text.contains("error msg"));
    assert_eq!(output.data["exit_code"], 1);
}

#[tokio::test]
async fn test_shell_command_missing_command_errors() {
    let step = drift_core::workflow::Step {
        id: "shell_missing".to_string(),
        step_type: StepType::ShellCommand,
        config: serde_json::json!({}),
        transitions: vec![],
    };

    let result = AcpServer::execute_shell_command(&step).await;
    assert!(result.is_err());
    match result.err().unwrap() {
        AcpServerError::InvalidRequest(msg) => {
            assert!(msg.contains("shell_command requires 'command'"));
        }
        e => panic!("Expected InvalidRequest error, got {:?}", e),
    }
}

// ========================================================================
// HTTP Call Tests
// ========================================================================

#[tokio::test]
async fn test_http_call_get_success() {
    let mock_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/test"))
        .respond_with(ResponseTemplate::new(200).set_body_string("hello"))
        .mount(&mock_server)
        .await;

    let step = drift_core::workflow::Step {
        id: "http_get".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": format!("{}/test", mock_server.uri()),
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "hello");
    assert_eq!(output.data["status"], 200);
}

#[tokio::test]
async fn test_http_call_post_with_body() {
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/echo"))
        .respond_with(|req: &Request| {
            let body = String::from_utf8_lossy(&req.body);
            ResponseTemplate::new(200).set_body_string(format!("echo: {}", body))
        })
        .mount(&mock_server)
        .await;

    let step = drift_core::workflow::Step {
        id: "http_post".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": format!("{}/echo", mock_server.uri()),
            "method": "POST",
            "body": "payload",
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert!(output.text.contains("payload"));
}

#[tokio::test]
async fn test_http_call_missing_url() {
    let step = drift_core::workflow::Step {
        id: "http_missing_url".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({}),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_err());
    match result.err().unwrap() {
        AcpServerError::InvalidRequest(msg) => {
            assert!(msg.contains("http_call requires 'url'"));
        }
        e => panic!("Expected InvalidRequest error, got {:?}", e),
    }
}

#[tokio::test]
async fn test_http_call_unsupported_method() {
    let step = drift_core::workflow::Step {
        id: "http_unsupported".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": "http://example.com/",
            "method": "TRACE",
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_err());
    match result.err().unwrap() {
        AcpServerError::InvalidRequest(msg) => {
            assert!(msg.contains("unsupported"));
        }
        e => panic!("Expected InvalidRequest error, got {:?}", e),
    }
}

#[tokio::test]
async fn test_http_call_server_error() {
    let mock_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/fail"))
        .respond_with(ResponseTemplate::new(500).set_body_string("server error"))
        .mount(&mock_server)
        .await;

    let step = drift_core::workflow::Step {
        id: "http_server_error".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": format!("{}/fail", mock_server.uri()),
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(!output.success);
    assert_eq!(output.text, "server error");
    assert_eq!(output.data["status"], 500);
}

#[tokio::test]
async fn test_http_call_put_and_delete() {
    let mock_server = MockServer::start().await;

    Mock::given(method("PUT"))
        .and(path("/resource"))
        .respond_with(|req: &Request| {
            let body = String::from_utf8_lossy(&req.body);
            ResponseTemplate::new(200).set_body_string(format!("updated: {}", body))
        })
        .mount(&mock_server)
        .await;

    Mock::given(method("DELETE"))
        .and(path("/resource"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mock_server)
        .await;

    let put_step = drift_core::workflow::Step {
        id: "http_put".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": format!("{}/resource", mock_server.uri()),
            "method": "PUT",
            "body": "new content",
        }),
        transitions: vec![],
    };

    let put_result = AcpServer::execute_http_call(&put_step).await;
    assert!(put_result.is_ok());
    let put_output = put_result.unwrap();
    assert!(put_output.success);
    assert!(put_output.text.contains("new content"));
    assert_eq!(put_output.data["status"], 200);

    let delete_step = drift_core::workflow::Step {
        id: "http_delete".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": format!("{}/resource", mock_server.uri()),
            "method": "DELETE",
        }),
        transitions: vec![],
    };

    let delete_result = AcpServer::execute_http_call(&delete_step).await;
    assert!(delete_result.is_ok());
    let delete_output = delete_result.unwrap();
    assert!(delete_output.success);
    assert_eq!(delete_output.data["status"], 204);
}

#[tokio::test]
async fn test_http_call_connection_failure() {
    let step = drift_core::workflow::Step {
        id: "http_conn_fail".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": "http://127.0.0.1:1/nonexistent",
            "timeout_seconds": 1,
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_err());
    match result.err().unwrap() {
        AcpServerError::ToolError(msg) => {
            assert!(msg.contains("http call failed"));
        }
        e => panic!("Expected ToolError, got {:?}", e),
    }
}

#[tokio::test]
async fn test_http_call_with_headers() {
    let mock_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/auth"))
        .and(wiremock::matchers::header("Authorization", "Bearer token123"))
        .and(wiremock::matchers::header("X-Custom-Header", "custom-value"))
        .respond_with(ResponseTemplate::new(200).set_body_string("authorized"))
        .mount(&mock_server)
        .await;

    let step = drift_core::workflow::Step {
        id: "http_headers".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": format!("{}/auth", mock_server.uri()),
            "headers": {
                "Authorization": "Bearer token123",
                "X-Custom-Header": "custom-value"
            }
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "authorized");
    assert_eq!(output.data["status"], 200);
}

#[tokio::test]
async fn test_http_call_json_body() {
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api"))
        .and(wiremock::matchers::header("Content-Type", "application/json"))
        .respond_with(|req: &Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "received": body,
                "success": true
            }))
        })
        .mount(&mock_server)
        .await;

    let step = drift_core::workflow::Step {
        id: "http_json".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": format!("{}/api", mock_server.uri()),
            "method": "POST",
            "body": {
                "name": "test",
                "value": 123,
                "nested": {
                    "key": "data"
                }
            }
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.data["status"], 201);

    let response_body: serde_json::Value = serde_json::from_str(&output.text).unwrap();
    assert_eq!(response_body["received"]["name"], "test");
    assert_eq!(response_body["received"]["value"], 123);
    assert_eq!(response_body["received"]["nested"]["key"], "data");
    assert_eq!(response_body["success"], true);
}

#[tokio::test]
async fn test_http_call_patch_method() {
    let mock_server = MockServer::start().await;

    Mock::given(method("PATCH"))
        .and(path("/resource"))
        .respond_with(|req: &Request| {
            let body = String::from_utf8_lossy(&req.body);
            ResponseTemplate::new(200).set_body_string(format!("patched: {}", body))
        })
        .mount(&mock_server)
        .await;

    let step = drift_core::workflow::Step {
        id: "http_patch".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": format!("{}/resource", mock_server.uri()),
            "method": "PATCH",
            "body": "update content",
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert!(output.text.contains("update content"));
    assert_eq!(output.data["status"], 200);
}

#[tokio::test]
async fn test_http_call_head_method() {
    let mock_server = MockServer::start().await;

    Mock::given(method("HEAD"))
        .and(path("/resource"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Length", "100")
                .insert_header("ETag", "\"abc123\""),
        )
        .mount(&mock_server)
        .await;

    let step = drift_core::workflow::Step {
        id: "http_head".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": format!("{}/resource", mock_server.uri()),
            "method": "HEAD",
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "");
    assert_eq!(output.data["status"], 200);
}

#[tokio::test]
async fn test_http_call_options_method() {
    let mock_server = MockServer::start().await;

    Mock::given(method("OPTIONS"))
        .and(path("/resource"))
        .respond_with(
            ResponseTemplate::new(204)
                .insert_header("Allow", "GET, POST, PUT, DELETE, OPTIONS")
                .insert_header("Access-Control-Allow-Origin", "*"),
        )
        .mount(&mock_server)
        .await;

    let step = drift_core::workflow::Step {
        id: "http_options".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": format!("{}/resource", mock_server.uri()),
            "method": "OPTIONS",
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.data["status"], 204);
}

#[tokio::test]
async fn test_http_call_invalid_header_name() {
    let step = drift_core::workflow::Step {
        id: "http_invalid_header".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": "http://example.com/",
            "headers": {
                "Invalid Header Name": "value"
            }
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_err());
    match result.err().unwrap() {
        AcpServerError::InvalidRequest(msg) => {
            assert!(msg.contains("invalid header name"));
        }
        e => panic!("Expected InvalidRequest, got {:?}", e),
    }
}

#[tokio::test]
async fn test_http_call_request_timeout() {
    let mock_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(2)))
        .mount(&mock_server)
        .await;

    let step = drift_core::workflow::Step {
        id: "http_timeout".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": format!("{}/slow", mock_server.uri()),
            "timeout_seconds": 1,
        }),
        transitions: vec![],
    };

    let start = std::time::Instant::now();
    let result = AcpServer::execute_http_call(&step).await;
    let elapsed = start.elapsed();

    assert!(result.is_err());
    match result.err().unwrap() {
        AcpServerError::ToolError(msg) => {
            assert!(msg.contains("http call failed"));
        }
        e => panic!("Expected ToolError, got {:?}", e),
    }
    assert!(
        elapsed < std::time::Duration::from_secs(3),
        "Request should timeout in ~1s, took {:?}",
        elapsed
    );
}

#[tokio::test]
async fn test_http_call_redirect_2xx() {
    let mock_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/redirect"))
        .respond_with(ResponseTemplate::new(299).set_body_string("late 2xx"))
        .mount(&mock_server)
        .await;

    let step = drift_core::workflow::Step {
        id: "http_299".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": format!("{}/redirect", mock_server.uri()),
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.data["status"], 299);
}

#[tokio::test]
async fn test_http_call_client_error_4xx() {
    let mock_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/forbidden"))
        .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
        .mount(&mock_server)
        .await;

    let step = drift_core::workflow::Step {
        id: "http_403".to_string(),
        step_type: StepType::HttpCall,
        config: serde_json::json!({
            "url": format!("{}/forbidden", mock_server.uri()),
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_http_call(&step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(!output.success);
    assert_eq!(output.text, "forbidden");
    assert_eq!(output.data["status"], 403);
}

// ========================================================================
// MCP Call Tests
// ========================================================================

struct MockMcpClientManager {
    preset_result: std::sync::Mutex<Option<Result<Value, drift_tools::McpError>>>,
    captured_tool_name: std::sync::Mutex<Option<String>>,
    captured_arguments: std::sync::Mutex<Option<Value>>,
}

impl MockMcpClientManager {
    fn new(result: Result<Value, drift_tools::McpError>) -> Self {
        Self {
            preset_result: std::sync::Mutex::new(Some(result)),
            captured_tool_name: std::sync::Mutex::new(None),
            captured_arguments: std::sync::Mutex::new(None),
        }
    }
}

impl McpClientProvider for MockMcpClientManager {
    fn execute_tool<'a>(
        &'a self,
        tool_name: &'a str,
        arguments: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, drift_tools::McpError>> + Send + 'a>> {
        Box::pin(async move {
            *self.captured_tool_name.lock().unwrap() = Some(tool_name.to_string());
            *self.captured_arguments.lock().unwrap() = Some(arguments);
            self.preset_result.lock().unwrap().take().unwrap_or(Ok(Value::Null))
        })
    }

    fn list_tools_with_schema<'a>(
        &'a self,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<drift_tools::McpToolInfo>, drift_tools::McpError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move { Ok(Vec::new()) })
    }

    fn connect_stdio<'a>(
        &'a self,
        _name: String,
        _command: String,
        _args: Vec<String>,
    ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>> {
        Box::pin(async move { Ok(()) })
    }

    fn connect_http<'a>(
        &'a self,
        _name: String,
        _url: String,
        _auth_header: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>> {
        Box::pin(async move { Ok(()) })
    }

    fn disconnect<'a>(
        &'a self,
        _name: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>> {
        Box::pin(async move { Ok(()) })
    }
}

fn make_server_state_with_mcp(mock: MockMcpClientManager) -> ServerState {
    let mock_provider = MockProvider::new(vec![]);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock_provider));
    ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(mock),
        session_manager: make_session_manager(),
        acp_binding: make_acp_binding(),
        workflow_definition: None,
        preload_session_id: None,
        stream: false,
        compaction: CompactionConfig::default(),
        context_window: 0,
        cancellations: Default::default(),
        connections: Default::default(),
        turn_timeout: None,
        model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
        api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        permissions: Default::default(),
        system_prompt: String::new(),
        memory: MemoryBinding::empty(),
        tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
        hooks: Default::default(),
        requires_reasoning_content_field: false,
        max_generations_per_turn: None,
        default_tool_timeout: Duration::from_secs(30),
        client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
        client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
        active_wakeups: Default::default(),
        resolved_path: None,
        provider_overrides: Default::default(),
        config: std::sync::Arc::new(crate::config::DriftConfig::default()),
    }
}

#[tokio::test]
async fn test_mcp_call_success() {
    let mock = MockMcpClientManager::new(Ok(json!({"status": "ok"})));
    let state = make_server_state_with_mcp(mock);

    let step = drift_core::workflow::Step {
        id: "test_step".to_string(),
        step_type: StepType::McpCall,
        config: json!({
            "tool_name": "server__tool",
            "arguments": {"key": "value"}
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_mcp_call(&state, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.data["status"], "ok");
    assert_eq!(output.step_id, "test_step");
}

#[tokio::test]
async fn test_mcp_call_missing_tool_name() {
    let mock = MockMcpClientManager::new(Ok(Value::Null));
    let state = make_server_state_with_mcp(mock);

    let step = drift_core::workflow::Step {
        id: "test_step".to_string(),
        step_type: StepType::McpCall,
        config: json!({}),
        transitions: vec![],
    };

    let result = AcpServer::execute_mcp_call(&state, &step).await;
    assert!(result.is_err());
    match result.unwrap_err() {
        AcpServerError::InvalidRequest(msg) => {
            assert!(msg.contains("tool_name"));
        }
        e => panic!("expected InvalidRequest, got {:?}", e),
    }
}

#[tokio::test]
async fn test_mcp_call_invalid_format() {
    let mock = MockMcpClientManager::new(Err(drift_tools::McpError::ToolNotFound(
        "Invalid tool name format: 'invalid'. Expected 'server_name__tool_name'".into(),
    )));
    let state = make_server_state_with_mcp(mock);

    let step = drift_core::workflow::Step {
        id: "test_step".to_string(),
        step_type: StepType::McpCall,
        config: json!({
            "tool_name": "invalid",
            "arguments": {}
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_mcp_call(&state, &step).await;
    assert!(result.is_err());
    match result.unwrap_err() {
        AcpServerError::ToolError(msg) => {
            assert!(msg.contains("MCP call failed"));
        }
        e => panic!("expected ToolError, got {:?}", e),
    }
}

#[tokio::test]
async fn test_mcp_call_mock_error() {
    let mock =
        MockMcpClientManager::new(Err(drift_tools::McpError::ServerNotFound("mock-server".into())));
    let state = make_server_state_with_mcp(mock);

    let step = drift_core::workflow::Step {
        id: "test_step".to_string(),
        step_type: StepType::McpCall,
        config: json!({
            "tool_name": "mock-server__tool",
            "arguments": {}
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_mcp_call(&state, &step).await;
    assert!(result.is_err());
    match result.unwrap_err() {
        AcpServerError::ToolError(msg) => {
            assert!(msg.contains("MCP call failed"));
            assert!(msg.contains("mock-server"));
        }
        e => panic!("expected ToolError, got {:?}", e),
    }
}

#[tokio::test]
async fn test_mcp_call_with_complex_arguments() {
    let expected_args = json!({
        "nested": {"key": "value"},
        "array": [1, 2, 3],
        "string": "hello"
    });
    let mock = MockMcpClientManager::new(Ok(json!({"result": "ok"})));
    let state = make_server_state_with_mcp(mock);

    let step = drift_core::workflow::Step {
        id: "test_step".to_string(),
        step_type: StepType::McpCall,
        config: json!({
            "tool_name": "server__tool",
            "arguments": expected_args
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_mcp_call(&state, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.data["result"], "ok");
}
