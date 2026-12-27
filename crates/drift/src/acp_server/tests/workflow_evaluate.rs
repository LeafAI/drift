use super::*;

// ========================================================================
// Evaluate Step Tests
// ========================================================================

#[tokio::test]
async fn test_evaluate_goal_met() {
    let responses = vec![GenerateResponse {
        text: "YES, the goal has been met.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock = MockProvider::new(responses);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));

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

    let session_id = DriftSessionId("eval-test-session".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
    state
        .session_manager
        .add_message(&session_id, Message::User("Test message".into()))
        .await
        .unwrap();

    let step = drift_core::workflow::Step {
        id: "eval_step".to_string(),
        step_type: StepType::Evaluate,
        config: serde_json::json!({}),
        transitions: vec![],
    };

    let result = AcpServer::execute_evaluate(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "YES, the goal has been met.");
    let goal_met = output.data.get("goal_met").and_then(|v| v.as_bool()).unwrap();
    assert!(goal_met);
}

#[tokio::test]
async fn test_evaluate_goal_not_met() {
    let responses = vec![GenerateResponse {
        text: "NO, goal not met yet.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock = MockProvider::new(responses);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));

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

    let session_id = DriftSessionId("eval-test-not-met".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
    state
        .session_manager
        .add_message(&session_id, Message::User("Test message".into()))
        .await
        .unwrap();

    let step = drift_core::workflow::Step {
        id: "eval_step".to_string(),
        step_type: StepType::Evaluate,
        config: serde_json::json!({}),
        transitions: vec![],
    };

    let result = AcpServer::execute_evaluate(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "NO, goal not met yet.");
    let goal_met = output.data.get("goal_met").and_then(|v| v.as_bool()).unwrap();
    assert!(!goal_met);
}

#[tokio::test]
async fn test_evaluate_uses_goal_check_prompt() {
    let responses = vec![GenerateResponse {
        text: "YES, done.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock = MockProvider::new(responses);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));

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

    let session_id = DriftSessionId("eval-custom-prompt".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
    state
        .session_manager
        .add_message(&session_id, Message::User("Test message".into()))
        .await
        .unwrap();

    let custom_prompt = "Is the task complete? Answer YES or NO.";
    let step = drift_core::workflow::Step {
        id: "eval_step".to_string(),
        step_type: StepType::Evaluate,
        config: serde_json::json!({
            "goal_check_prompt": custom_prompt,
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_evaluate(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "YES, done.");
    let goal_met = output.data.get("goal_met").and_then(|v| v.as_bool()).unwrap();
    assert!(goal_met);
}

#[tokio::test]
async fn test_evaluate_no_tool_calls_true() {
    let responses = vec![GenerateResponse {
        text: "YES, goal is met.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock = MockProvider::new(responses);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));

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

    let session_id = DriftSessionId("eval-no-tool-calls-true".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
    state
        .session_manager
        .add_message(&session_id, Message::User("Test message".into()))
        .await
        .unwrap();

    let step = drift_core::workflow::Step {
        id: "eval_step".to_string(),
        step_type: StepType::Evaluate,
        config: serde_json::json!({
            "no_tool_calls": true,
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_evaluate(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "YES, goal is met.");
    let goal_met = output.data.get("goal_met").and_then(|v| v.as_bool()).unwrap();
    assert!(goal_met);
}

#[tokio::test]
async fn test_evaluate_no_tool_calls_false() {
    let responses = vec![GenerateResponse {
        text: "NO, goal is not met yet.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock = MockProvider::new(responses);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));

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

    let session_id = DriftSessionId("eval-no-tool-calls-false".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
    state
        .session_manager
        .add_message(&session_id, Message::User("Test message".into()))
        .await
        .unwrap();

    let step = drift_core::workflow::Step {
        id: "eval_step".to_string(),
        step_type: StepType::Evaluate,
        config: serde_json::json!({
            "no_tool_calls": false,
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_evaluate(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "NO, goal is not met yet.");
    let goal_met = output.data.get("goal_met").and_then(|v| v.as_bool()).unwrap();
    assert!(!goal_met);
}
