use super::*;

// ========================================================================
// ACP Session Step Tests
// ========================================================================

struct SlowMockProvider {
    sleep_ms: u64,
}

#[async_trait]
impl TextGenerator for SlowMockProvider {
    async fn generate_text(
        &mut self,
        _messages: Messages,
    ) -> drift_provider::DriftProviderResult<GenerateResponse> {
        tokio::time::sleep(Duration::from_millis(self.sleep_ms)).await;
        Ok(GenerateResponse {
            text: "slow response".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        })
    }

    async fn generate_text_with_tools(
        &mut self,
        _messages: Messages,
        _tools: Option<ToolList>,
    ) -> drift_provider::DriftProviderResult<GenerateResponse> {
        tokio::time::sleep(Duration::from_millis(self.sleep_ms)).await;
        Ok(GenerateResponse {
            text: "slow response with tools".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn test_execute_acp_session_success() {
    let responses = vec![GenerateResponse {
        text: "Task completed successfully.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock = MockProvider::new(responses);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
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
    };

    let session_id = DriftSessionId("parent-session".to_string());

    let step = drift_core::workflow::Step {
        id: "acp_step".to_string(),
        step_type: StepType::AcpSession,
        config: json!({
            "prompt": "What is 2 + 2?",
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert_eq!(output.step_id, "acp_step");
    assert!(output.success);
    assert_eq!(output.text, "Task completed successfully.");
}

#[tokio::test]
async fn test_execute_acp_session_cleans_up_sub_session() {
    let responses = vec![GenerateResponse {
        text: "done".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock = MockProvider::new(responses);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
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
    };

    let session_id = DriftSessionId("parent-cleanup".to_string());
    let step = drift_core::workflow::Step {
        id: "acp_cleanup".to_string(),
        step_type: StepType::AcpSession,
        config: json!({ "prompt": "hi" }),
        transitions: vec![],
    };

    let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
    assert!(result.is_ok());

    let sessions = state.session_manager.list_sessions().await;
    let leaked: Vec<String> =
        sessions.iter().map(|s| s.id.0.clone()).filter(|id| id.starts_with("sub-")).collect();
    assert!(leaked.is_empty(), "sub-session leaked: {:?}", leaked);
}

#[tokio::test]
async fn test_execute_script_step_runs_inline_script() {
    let mock = MockProvider::new(vec![]);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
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
    };

    let step = drift_core::workflow::Step {
        id: "script_step".to_string(),
        step_type: StepType::Script,
        config: json!({ "source": "let x = 1 + 2;" }),
        transitions: vec![],
    };

    let result = AcpServer::execute_script(&state, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert_eq!(output.step_id, "script_step");
    assert!(output.success, "script should run: {}", output.text);
    assert_eq!(output.data["executed"], true);
}

#[tokio::test]
async fn test_execute_acp_session_provider_error() {
    let responses = vec![];
    let mock = MockProvider::new(responses);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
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
    };

    let session_id = DriftSessionId("parent-session-error".to_string());

    let step = drift_core::workflow::Step {
        id: "acp_step_error".to_string(),
        step_type: StepType::AcpSession,
        config: json!({
            "prompt": "This will fail",
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert_eq!(output.step_id, "acp_step_error");
    assert!(!output.success);
    assert!(output.text.contains("Provider error"));
}

#[tokio::test]
async fn test_execute_acp_session_timeout() {
    let slow_mock = SlowMockProvider { sleep_ms: 2000 };
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(slow_mock));

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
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
    };

    let session_id = DriftSessionId("parent-session-timeout".to_string());

    let step = drift_core::workflow::Step {
        id: "acp_step_timeout".to_string(),
        step_type: StepType::AcpSession,
        config: json!({
            "prompt": "This will timeout",
            "timeout_seconds": 1,
        }),
        transitions: vec![],
    };

    let start = std::time::Instant::now();
    let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
    let elapsed = start.elapsed();

    assert!(result.is_ok());
    let output = result.unwrap();
    assert_eq!(output.step_id, "acp_step_timeout");
    assert!(!output.success);
    assert!(output.text.contains("timed out after 1s"));
    assert!(output.data["timeout"].as_bool().unwrap_or(false));
    assert!(
        elapsed < Duration::from_millis(1500),
        "Timeout should fire in ~1s, took {:?}",
        elapsed
    );
}

#[tokio::test]
async fn test_execute_acp_session_empty_prompt() {
    let responses = vec![GenerateResponse {
        text: "Default prompt response.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock = MockProvider::new(responses);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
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
    };

    let session_id = DriftSessionId("parent-session-empty".to_string());

    let step = drift_core::workflow::Step {
        id: "acp_step_empty".to_string(),
        step_type: StepType::AcpSession,
        config: json!({
            "prompt": "",
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "Default prompt response.");
}

#[tokio::test]
async fn test_execute_acp_session_with_system_prompt() {
    let responses = vec![GenerateResponse {
        text: "System prompt respected.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock = MockProvider::new(responses);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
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
    };

    let session_id = DriftSessionId("parent-session-sys".to_string());

    let step = drift_core::workflow::Step {
        id: "acp_step_sys".to_string(),
        step_type: StepType::AcpSession,
        config: json!({
            "prompt": "Hello",
            "system_prompt": "You are a helpful assistant.",
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "System prompt respected.");
}

#[tokio::test]
async fn test_execute_acp_session_default_timeout() {
    let responses = vec![GenerateResponse {
        text: "Fast response".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock = MockProvider::new(responses);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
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
    };

    let session_id = DriftSessionId("parent-session-default-timeout".to_string());

    let step = drift_core::workflow::Step {
        id: "acp_step_default_timeout".to_string(),
        step_type: StepType::AcpSession,
        config: json!({
            "prompt": "Hello",
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "Fast response");
}

#[tokio::test]
async fn test_execute_acp_session_with_tools() {
    let responses = vec![GenerateResponse {
        text: "Used tools successfully.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock = MockProvider::new(responses);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

    let mut tool_registry = ToolRegistry::new();
    tool_registry.register("mock_tool", MockTool);

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(tool_registry),
        mcp_client_manager: Arc::new(McpClientManager::new()),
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
    };

    let session_id = DriftSessionId("parent-session-tools".to_string());

    let step = drift_core::workflow::Step {
        id: "acp_step_tools".to_string(),
        step_type: StepType::AcpSession,
        config: json!({
            "prompt": "Use the mock tool",
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "Used tools successfully.");
}

#[tokio::test]
async fn test_execute_acp_session_whitespace_prompt() {
    let responses = vec![GenerateResponse {
        text: "Handled whitespace prompt.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock = MockProvider::new(responses);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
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
    };

    let session_id = DriftSessionId("parent-session-whitespace".to_string());

    let step = drift_core::workflow::Step {
        id: "acp_step_whitespace".to_string(),
        step_type: StepType::AcpSession,
        config: json!({
            "prompt": "   \n\t  ",
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "Handled whitespace prompt.");
}
