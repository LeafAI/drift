use super::*;

#[tokio::test]
async fn test_step_timeout_triggered() {
    let state = make_timeout_server_state();
    let yaml = r#"
name: timeout_triggered_test
steps:
  - id: s1
    type: shell_command
    config:
      command: "sleep"
      args: ["2"]
      timeout_seconds: 1
    transitions:
      - condition: on_complete
        next: end
"#;
    state.session_manager.create_session_with_id("timeout-trigger", "test".to_string()).await;
    let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
    let result = AcpServer::run_workflow(state, "timeout-trigger", &wf, None).await;
    assert!(result.is_ok(), "workflow should complete even on timeout: {:?}", result.err());
    let text = result.unwrap();
    assert!(
        text.to_lowercase().contains("timeout"),
        "output should contain 'timeout', got: {}",
        text
    );
    assert!(text.contains("after 1s"), "timeout message should mention 1 second, got: {}", text);
}

#[tokio::test]
async fn test_step_timeout_transition() {
    let state = make_timeout_server_state();
    let yaml = r#"
name: timeout_transition_test
steps:
  - id: s1
    type: shell_command
    config:
      command: "sleep"
      args: ["2"]
      timeout_seconds: 1
    transitions:
      - condition: on_timeout
        next: end
      - condition: on_complete
        next: end
"#;
    state.session_manager.create_session_with_id("timeout-transition", "test".to_string()).await;
    let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
    let result = AcpServer::run_workflow(state, "timeout-transition", &wf, None).await;
    assert!(result.is_ok(), "workflow should end via on_timeout: {:?}", result.err());
    let text = result.unwrap();
    assert!(
        text.to_lowercase().contains("timeout"),
        "output should contain 'timeout' when on_timeout transition fires, got: {}",
        text
    );
}

#[tokio::test]
async fn test_step_timeout_override() {
    let state = make_timeout_server_state();
    let yaml = r#"
name: timeout_override_test
globals:
  timeout_seconds: 300
steps:
  - id: s1
    type: shell_command
    config:
      command: "sleep"
      args: ["5"]
      timeout_seconds: 1
    transitions:
      - condition: on_complete
        next: end
"#;
    state.session_manager.create_session_with_id("timeout-override", "test".to_string()).await;
    let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
    let start = std::time::Instant::now();
    let result = AcpServer::run_workflow(state, "timeout-override", &wf, None).await;
    let elapsed = start.elapsed();
    assert!(
        result.is_ok(),
        "workflow should complete when step-level timeout overrides global: {:?}",
        result.err()
    );
    let text = result.unwrap();
    assert!(
        text.to_lowercase().contains("timeout"),
        "output should indicate timeout, got: {}",
        text
    );
    // Step-level timeout (1s) should take effect, not global (300s).
    assert!(
        text.contains("after 1s"),
        "should reflect step-level timeout of 1s, not global 300s, got: {}",
        text
    );
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "step-level timeout should fire quickly (took {:?})",
        elapsed
    );
}

// ========================================================================
// Max Iterations Tests
// ========================================================================

#[tokio::test]
async fn test_max_iterations_enforced() {
    let responses = vec![
        GenerateResponse {
            text: "Working on it.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "NO, not done yet.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "Still working.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "NO, still not done.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "Final attempt.".to_string(),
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

    let yaml = r#"
name: max_iterations_test
description: Test max_iterations enforcement on evaluate step
steps:
  - id: init
    type: initialize
    config:
      goal: "Test max iterations"
    transitions:
      - condition: on_complete
        next: agent
  - id: agent
    type: agent_turn
    config: {}
    transitions:
      - condition: on_complete
        next: evaluate
  - id: evaluate
    type: evaluate
    config:
      max_iterations: 2
      goal_check_prompt: "Is the goal met?"
    transitions:
      - condition: terminated
        next: end
      - condition: continue
        next: agent
"#;
    state.session_manager.create_session_with_id("max-iter-test", "test".to_string()).await;
    let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
    let result = AcpServer::run_workflow(state, "max-iter-test", &wf, None).await;

    assert!(result.is_ok(), "Workflow should complete: {:?}", result.err());
    let text = result.unwrap();
    assert!(
        text.contains("max_iterations (2) reached"),
        "Should terminate due to max_iterations, got: {}",
        text
    );
}

#[tokio::test]
async fn test_max_iterations_none_unlimited() {
    let responses = vec![
        GenerateResponse {
            text: "Step 1 done.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "NO, not done.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "Step 2 done.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "NO, still not done.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "Step 3 done.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "YES, goal met now.".to_string(),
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

    let yaml = r#"
name: max_iterations_none_test
description: Test no max_iterations means unlimited
steps:
  - id: init
    type: initialize
    config:
      goal: "Test unlimited iterations"
    transitions:
      - condition: on_complete
        next: agent
  - id: agent
    type: agent_turn
    config: {}
    transitions:
      - condition: on_complete
        next: evaluate
  - id: evaluate
    type: evaluate
    config:
      goal_check_prompt: "Is the goal met?"
    transitions:
      - condition: terminated
        next: end
      - condition: continue
        next: agent
"#;
    state.session_manager.create_session_with_id("max-iter-none-test", "test".to_string()).await;
    let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
    let result = AcpServer::run_workflow(state, "max-iter-none-test", &wf, None).await;

    assert!(result.is_ok(), "Workflow should complete: {:?}", result.err());
    let text = result.unwrap();
    assert!(!text.contains("max_iterations"), "Should NOT mention max_iterations, got: {}", text);
    assert!(
        text.contains("YES, goal met now."),
        "Should complete when LLM says YES, got: {}",
        text
    );
}
