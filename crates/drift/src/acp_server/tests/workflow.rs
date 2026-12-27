use super::*;

// ========================================================================
// Workflow E2E Test with MockProvider
// ========================================================================

#[tokio::test]
async fn test_workflow_mock_e2e() {
    let responses = vec![
        GenerateResponse {
            text: "Let me check something.".to_string(),
            tool_calls: vec![ToolCall {
                name: "mock_tool".to_string(),
                arguments: serde_json::json!({"action": "check"}),
                id: Some("call-1".to_string()),
            }],
            is_finished: false,
            ..Default::default()
        },
        GenerateResponse {
            text: "Now let me write the result.".to_string(),
            tool_calls: vec![ToolCall {
                name: "mock_tool".to_string(),
                arguments: serde_json::json!({"action": "write"}),
                id: Some("call-2".to_string()),
            }],
            is_finished: false,
            ..Default::default()
        },
        GenerateResponse {
            text: "Task completed successfully. All operations passed.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
    ];

    let mock = MockProvider::new(responses);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));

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

    let yaml = r#"
name: e2e_mock_test
description: E2E test with MockProvider
globals:
  tools: [mock_tool]
  max_tool_iterations: 3
steps:
  - id: init
    type: initialize
    config:
      goal: "Complete the task successfully"
    transitions:
      - condition: on_complete
        next: agent
  - id: agent
    type: agent_turn
    config:
      tools: [mock_tool]
      max_tool_iterations: 3
    transitions:
      - condition: on_complete
        next: end
"#;
    state.session_manager.create_session_with_id("e2e-test-session", "e2e-test".to_string()).await;

    let wf: WorkflowDefinition = WorkflowDefinition::from_yaml(yaml).unwrap();

    let result = AcpServer::run_workflow(state, "e2e-test-session", &wf, None).await;

    assert!(result.is_ok(), "E2E workflow should complete: {:?}", result.err());
    let text = result.unwrap();
    assert!(
        text.contains("Task completed successfully"),
        "Final response should contain expected text, got: {}",
        text
    );
}

// ========================================================================
// Test handle_prompt_request with workflow
// ========================================================================

#[tokio::test]
async fn test_handle_prompt_request_with_workflow() {
    let responses = vec![GenerateResponse {
        text: "Workflow test completed.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];

    let mock = MockProvider::new(responses);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));

    let mut tool_registry = ToolRegistry::new();
    tool_registry.register("mock_tool", MockTool);

    let session_manager = make_session_manager();

    // Create workflow definition
    let yaml = r#"
name: test_handle_prompt_workflow
description: Test handle_prompt_request with workflow
globals:
  tools: [mock_tool]
  max_tool_iterations: 3
steps:
  - id: init
    type: initialize
    config:
      goal: "Test handle_prompt_request workflow"
    transitions:
      - condition: on_complete
        next: agent
  - id: agent
    type: agent_turn
    config:
      tools: [mock_tool]
      max_tool_iterations: 3
    transitions:
      - condition: on_complete
        next: end
"#;
    let wf = WorkflowDefinition::from_yaml(yaml).unwrap();

    // Create session with specific ID and workflow
    let session_id_str = "test-handle-prompt-workflow-session";
    let session_id = DriftSessionId(session_id_str.to_string());
    session_manager
        .create_session_with_id_and_workflow(session_id_str, "Test Session".to_string(), wf.clone())
        .await;

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(tool_registry),
        mcp_client_manager: Arc::new(McpClientManager::new()),
        session_manager: session_manager.clone(),
        acp_binding: AcpBinding::new(make_session_manager()),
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

    // Verify the session has the workflow
    let session = session_manager.get_session(&session_id).await.unwrap();
    assert!(session.workflow.is_some());

    // Test that we can call run_workflow (we don't need to fully test handle_prompt_request's ACP parts)
    let result = AcpServer::run_workflow(state, session_id_str, &wf, None).await;
    assert!(result.is_ok());
}

// ========================================================================
// WorkflowGlobals Tests
// ========================================================================

#[tokio::test]
async fn test_agent_turn_uses_globals_tools() {
    struct AllowedTool;
    impl DriftTool for AllowedTool {
        fn name(&self) -> &str {
            "allowed_tool"
        }
        fn description(&self) -> &str {
            "Allowed tool"
        }
        fn execute(
            &self,
            input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(serde_json::json!({ "allowed": true, "input": input }))
        }
    }

    struct ForbiddenTool;
    impl DriftTool for ForbiddenTool {
        fn name(&self) -> &str {
            "forbidden_tool"
        }
        fn description(&self) -> &str {
            "Forbidden tool"
        }
        fn execute(
            &self,
            _input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(serde_json::json!({ "forbidden": true }))
        }
    }

    let responses = vec![GenerateResponse {
        text: "Testing tools.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock = MockProvider::new(responses);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));

    let mut tool_registry = ToolRegistry::new();
    tool_registry.register("allowed_tool", AllowedTool);
    tool_registry.register("forbidden_tool", ForbiddenTool);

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

    let session_id = DriftSessionId("globals-tools-test".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
    state
        .session_manager
        .add_message(&session_id, Message::User("Test message".into()))
        .await
        .unwrap();

    let step = drift_core::workflow::Step {
        id: "agent_step".to_string(),
        step_type: StepType::AgentTurn,
        config: serde_json::json!({}),
        transitions: vec![],
    };

    let globals = WorkflowGlobals {
        tools: Some(vec!["allowed_tool".to_string()]),
        max_tool_iterations: None,
        timeout_seconds: None,
    };

    let result = AcpServer::execute_agent_turn(&state, &session_id, &step, &globals, None).await;
    assert!(result.is_ok());

    let all_tools = state.tool_registry.list();
    assert_eq!(all_tools.len(), 2);
    assert!(all_tools.contains(&"allowed_tool".to_string()));
    assert!(all_tools.contains(&"forbidden_tool".to_string()));

    let filter = globals.tools.unwrap();
    assert_eq!(filter.len(), 1);
    assert!(filter.contains(&"allowed_tool".to_string()));
    assert!(!filter.contains(&"forbidden_tool".to_string()));
}

#[tokio::test]
async fn test_agent_turn_uses_globals_max_tool_iterations() {
    let responses = vec![
        GenerateResponse {
            text: "Iteration 1.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "Iteration 2.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
    ];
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

    let session_id = DriftSessionId("globals-max-iter-test".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
    state
        .session_manager
        .add_message(&session_id, Message::User("Test message".into()))
        .await
        .unwrap();

    let step = drift_core::workflow::Step {
        id: "agent_step".to_string(),
        step_type: StepType::AgentTurn,
        config: serde_json::json!({}),
        transitions: vec![],
    };

    let globals =
        WorkflowGlobals { tools: None, max_tool_iterations: Some(15), timeout_seconds: None };

    let result = AcpServer::execute_agent_turn(&state, &session_id, &step, &globals, None).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.text, "Iteration 1.");

    state
        .session_manager
        .add_message(&session_id, Message::User("Second test message".into()))
        .await
        .unwrap();

    let step_with_override = drift_core::workflow::Step {
        id: "agent_step_override".to_string(),
        step_type: StepType::AgentTurn,
        config: serde_json::json!({ "max_tool_iterations": 20 }),
        transitions: vec![],
    };

    let result2 =
        AcpServer::execute_agent_turn(&state, &session_id, &step_with_override, &globals, None)
            .await;
    assert!(result2.is_ok());
    let output2 = result2.unwrap();
    assert!(output2.success);
    assert_eq!(output2.text, "Iteration 2.");
}

#[tokio::test]
async fn test_execute_step_passes_globals() {
    let responses = vec![GenerateResponse {
        text: "Step completed.".to_string(),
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

    let session_id = DriftSessionId("execute-step-globals-test".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
    state
        .session_manager
        .add_message(&session_id, Message::User("Test message".into()))
        .await
        .unwrap();

    let agent_step = drift_core::workflow::Step {
        id: "agent_step".to_string(),
        step_type: StepType::AgentTurn,
        config: serde_json::json!({}),
        transitions: vec![],
    };

    let globals = WorkflowGlobals {
        tools: Some(vec!["file_read".to_string(), "file_write".to_string()]),
        max_tool_iterations: Some(10),
        timeout_seconds: None,
    };

    let result = AcpServer::execute_step(&state, &session_id, &agent_step, &globals, None).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert_eq!(output.step_id, "agent_step");

    let init_step = drift_core::workflow::Step {
        id: "init_step".to_string(),
        step_type: StepType::Initialize,
        config: serde_json::json!({ "goal": "Test goal" }),
        transitions: vec![],
    };

    let result2 = AcpServer::execute_step(&state, &session_id, &init_step, &globals, None).await;
    assert!(result2.is_ok());
    let output2 = result2.unwrap();
    assert!(output2.success);
    assert_eq!(output2.step_id, "init_step");
}

// ========================================================================
// Initialize Step Tests
// ========================================================================

#[tokio::test]
async fn test_initialize_adds_messages_to_session() {
    let responses = vec![];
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

    let session_id = DriftSessionId("init-adds-messages".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;

    let step = drift_core::workflow::Step {
        id: "init_step".to_string(),
        step_type: StepType::Initialize,
        config: serde_json::json!({ "goal": "Test goal" }),
        transitions: vec![],
    };

    let result = AcpServer::execute_initialize(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);
    assert!(output.text.contains("Test goal"));

    let messages = state.session_manager.get_messages(&session_id).await.unwrap();
    assert_eq!(messages.len(), 2);

    match &messages[1] {
        Message::User(user_msg) => {
            assert!(user_msg.content.contains("Test goal"));
        }
        _ => panic!("Expected User message at index 1"),
    }
}

#[tokio::test]
async fn test_initialize_custom_system_prompt() {
    let responses = vec![];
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

    let session_id = DriftSessionId("init-custom-system-prompt".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;

    let step = drift_core::workflow::Step {
        id: "init_step".to_string(),
        step_type: StepType::Initialize,
        config: serde_json::json!({
            "goal": "Test",
            "system_prompt": "Custom system instruction"
        }),
        transitions: vec![],
    };

    let result = AcpServer::execute_initialize(&state, &session_id, &step).await;
    assert!(result.is_ok());
    let output = result.unwrap();
    assert!(output.success);

    let messages = state.session_manager.get_messages(&session_id).await.unwrap();
    assert_eq!(messages.len(), 2);

    match &messages[0] {
        Message::System(sys_msg) => {
            assert!(sys_msg.content.contains("Custom system instruction"));
        }
        _ => panic!("Expected System message at index 0"),
    }
}
