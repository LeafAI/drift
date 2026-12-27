use super::*;

#[tokio::test]
async fn build_llm_tool_list_merges_registry_and_mcp_tools() {
    let mcp_tools = vec![drift_tools::McpToolInfo {
        name: "files__read".to_string(),
        description: Some("Read".to_string()),
        input_schema: json!({"type": "object"}),
    }];
    let mock = RecordingMcpClient::new(mcp_tools);

    let mut registry = ToolRegistry::new();
    registry.register("directory_create", drift_tools::DirectoryCreateTool);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(MockProvider::new(vec![])));
    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(registry),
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
    };

    let tool_list = AcpServer::build_llm_tool_list(&state, None, SessionContext::test()).await;
    let names: Vec<String> =
        tool_list.tools.lock().unwrap().iter().map(|t| t.name.clone()).collect();
    assert!(names.contains(&"directory_create".to_string()), "registry tool present: {:?}", names);
    assert!(names.contains(&"files__read".to_string()), "mcp tool present: {:?}", names);
}

/// Provider mock that records the tool names passed to
/// `generate_text_with_tools` (`None` when no tools were given) and
/// replays preset responses in order.
type CapturedToolNames = Arc<std::sync::Mutex<Vec<Option<Vec<String>>>>>;

struct ToolCapturingProvider {
    captured: CapturedToolNames,
    responses: std::sync::Mutex<Vec<GenerateResponse>>,
}

impl ToolCapturingProvider {
    fn new(responses: Vec<GenerateResponse>) -> (Self, CapturedToolNames) {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Self { captured: Arc::clone(&captured), responses: std::sync::Mutex::new(responses) },
            captured,
        )
    }

    fn next_response(&self) -> DriftProviderResult<GenerateResponse> {
        let mut responses = self.responses.lock().unwrap();
        if responses.is_empty() {
            return Err(DriftProviderError::InitializationError("no more mock responses".into()));
        }
        Ok(responses.remove(0))
    }
}

#[async_trait]
impl TextGenerator for ToolCapturingProvider {
    async fn generate_text(
        &mut self,
        _messages: Messages,
    ) -> DriftProviderResult<GenerateResponse> {
        self.next_response()
    }

    async fn generate_text_with_tools(
        &mut self,
        _messages: Messages,
        tools: Option<ToolList>,
    ) -> DriftProviderResult<GenerateResponse> {
        let names = tools.map(|list| {
            list.tools.lock().unwrap().iter().map(|t| t.name.clone()).collect::<Vec<_>>()
        });
        self.captured.lock().unwrap().push(names);
        self.next_response()
    }
}

fn agent_turn_step(config: serde_json::Value) -> drift_core::workflow::Step {
    drift_core::workflow::Step {
        id: "agent_step".to_string(),
        step_type: StepType::AgentTurn,
        config,
        transitions: vec![],
    }
}

fn no_globals() -> WorkflowGlobals {
    WorkflowGlobals { tools: None, max_tool_iterations: None, timeout_seconds: None }
}

#[tokio::test]
async fn build_llm_tool_list_filter_applies_to_mcp_registry_and_special_tools() {
    let mcp = RecordingMcpClient::new(vec![
        mcp_tool_info("contexts__status"),
        mcp_tool_info("files__read"),
    ]);
    let mut registry = ToolRegistry::new();
    registry.register("directory_create", drift_tools::DirectoryCreateTool);
    registry.register("mock_tool", MockTool);
    let state = make_state_with_parts(empty_mock_provider(), Arc::new(registry), Arc::new(mcp));

    let filter = vec!["contexts__status".to_string(), "mock_tool".to_string()];
    let tool_list =
        AcpServer::build_llm_tool_list(&state, Some(&filter), SessionContext::test()).await;
    let names: Vec<String> =
        tool_list.tools.lock().unwrap().iter().map(|t| t.name.clone()).collect();

    assert!(
        names.contains(&"contexts__status".to_string()),
        "named MCP tool included: {:?}",
        names
    );
    assert!(names.contains(&"mock_tool".to_string()), "named registry tool included: {:?}", names);
    assert!(!names.contains(&"files__read".to_string()), "unnamed MCP tool excluded: {:?}", names);
    assert!(
        !names.contains(&"directory_create".to_string()),
        "unnamed registry tool excluded: {:?}",
        names
    );
    assert!(
        !names.contains(&drift_tools::ASK_USER_TOOL_NAME.to_string()),
        "special tools excluded by filter: {:?}",
        names
    );
    assert_eq!(names.len(), 2);
}

#[tokio::test]
async fn split_peer_tools_are_advertised_and_independently_filterable() {
    let state = make_state_with_parts(
        empty_mock_provider(),
        Arc::new(ToolRegistry::new()),
        Arc::new(RecordingMcpClient::new(vec![])),
    );
    let all = AcpServer::build_llm_tool_list(&state, None, SessionContext::test()).await;
    let names = all.tools.lock().unwrap().iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    for name in [
        "prompt",
        "session_list",
        "agent_prompt",
        "agent_session",
        "agent_open",
        "agent_close",
        "agent_peers",
    ] {
        assert!(names.iter().any(|n| n == name), "missing {name}");
    }
    assert!(!names.iter().any(|n| n == "agent_talk"));
    for name in ["agent_prompt", "agent_session"] {
        let filter = vec![name.to_string()];
        let list =
            AcpServer::build_llm_tool_list(&state, Some(&filter), SessionContext::test()).await;
        let actual = list.tools.lock().unwrap().iter().map(|t| t.name.clone()).collect::<Vec<_>>();
        assert_eq!(actual, filter);
    }
}

#[tokio::test]
async fn build_llm_tool_list_filter_matching_nothing_yields_empty_list() {
    let mcp = RecordingMcpClient::new(vec![mcp_tool_info("contexts__status")]);
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let state = make_state_with_parts(empty_mock_provider(), Arc::new(registry), Arc::new(mcp));

    let filter = vec!["nonexistent_tool".to_string()];
    let tool_list =
        AcpServer::build_llm_tool_list(&state, Some(&filter), SessionContext::test()).await;
    assert!(tool_list.tools.lock().unwrap().is_empty());
}

#[tokio::test]
async fn agent_turn_exposes_mcp_tools_to_provider() {
    let (capturing, captured) = ToolCapturingProvider::new(vec![text_only_response("done")]);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(capturing));
    let mcp = RecordingMcpClient::new(vec![mcp_tool_info("contexts__status")]);
    let state = make_state_with_parts(provider, Arc::new(ToolRegistry::new()), Arc::new(mcp));
    let session_id = session_with_user_message(&state, "agent-turn-mcp-tools").await;

    let result = AcpServer::execute_agent_turn(
        &state,
        &session_id,
        &agent_turn_step(json!({})),
        &no_globals(),
        None,
    )
    .await;
    assert!(result.is_ok());

    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let names = calls[0].as_ref().expect("tools passed to provider");
    assert!(
        names.contains(&"contexts__status".to_string()),
        "mcp tool exposed in workflow step: {:?}",
        names
    );
}

#[tokio::test]
async fn agent_turn_step_tools_filter_covers_mcp_tools() {
    let (capturing, captured) = ToolCapturingProvider::new(vec![text_only_response("done")]);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(capturing));
    let mcp = RecordingMcpClient::new(vec![
        mcp_tool_info("contexts__status"),
        mcp_tool_info("files__read"),
    ]);
    let state = make_state_with_parts(provider, Arc::new(ToolRegistry::new()), Arc::new(mcp));
    let session_id = session_with_user_message(&state, "agent-turn-mcp-filter").await;

    let step = agent_turn_step(json!({ "tools": ["contexts__status"] }));
    let result =
        AcpServer::execute_agent_turn(&state, &session_id, &step, &no_globals(), None).await;
    assert!(result.is_ok());

    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let names = calls[0].as_ref().expect("tools passed to provider");
    assert!(
        names.contains(&"contexts__status".to_string()),
        "filtered-in MCP tool present: {:?}",
        names
    );
    assert!(
        !names.contains(&"files__read".to_string()),
        "filtered-out MCP tool absent: {:?}",
        names
    );
}

#[tokio::test]
async fn agent_turn_filter_matching_nothing_passes_no_tools() {
    let (capturing, captured) = ToolCapturingProvider::new(vec![text_only_response("done")]);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(capturing));
    let mcp = RecordingMcpClient::new(vec![mcp_tool_info("contexts__status")]);
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let state = make_state_with_parts(provider, Arc::new(registry), Arc::new(mcp));
    let session_id = session_with_user_message(&state, "agent-turn-empty-filter").await;

    let step = agent_turn_step(json!({ "tools": ["nonexistent_tool"] }));
    let result =
        AcpServer::execute_agent_turn(&state, &session_id, &step, &no_globals(), None).await;
    assert!(result.is_ok());

    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].is_none(), "empty filtered list must become None: {:?}", calls[0]);
}

#[tokio::test]
async fn agent_turn_executes_mcp_tool_calls_via_manager() {
    let tool_call = ToolCall {
        name: "contexts__status".to_string(),
        arguments: json!({}),
        id: Some("call-1".to_string()),
    };
    let responses = vec![
        GenerateResponse {
            text: String::new(),
            tool_calls: vec![tool_call],
            is_finished: false,
            ..Default::default()
        },
        text_only_response("final"),
    ];
    let (capturing, _captured) = ToolCapturingProvider::new(responses);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(capturing));
    let (mcp, executed) =
        ExecutingMcpClient::new(vec![mcp_tool_info("contexts__status")], json!({"ok": true}));
    let state = make_state_with_parts(provider, Arc::new(ToolRegistry::new()), Arc::new(mcp));
    let session_id = session_with_user_message(&state, "agent-turn-mcp-exec").await;

    let result = AcpServer::execute_agent_turn(
        &state,
        &session_id,
        &agent_turn_step(json!({})),
        &no_globals(),
        None,
    )
    .await
    .unwrap();
    assert!(result.success);
    assert_eq!(result.text, "final");

    let executed = executed.lock().unwrap();
    assert_eq!(executed.len(), 1, "MCP tool routed to the client manager");
    assert_eq!(executed[0].0, "contexts__status");
    assert_eq!(executed[0].1, json!({}));
}

/// Main turn loop: when the provider returns an MCP tool call with no
/// pre-executed inline result, the loop must route execution through the
/// MCP client manager instead of failing with "Tool not found".
#[tokio::test]
async fn main_loop_executes_mcp_tool_calls_via_manager() {
    let tool_call = ToolCall {
        name: "contexts__status".to_string(),
        arguments: json!({}),
        id: Some("call-1".to_string()),
    };
    let mut q = std::collections::VecDeque::new();
    q.push_back(Ok(GenerateResponse {
        text: String::new(),
        tool_calls: vec![tool_call],
        is_finished: false,
        ..Default::default()
    }));
    q.push_back(Ok(text_only_response("final")));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };
    let (mcp, executed) =
        ExecutingMcpClient::new(vec![mcp_tool_info("contexts__status")], json!({"ok": true}));
    let state = make_state_with_parts(
        Arc::new(Mutex::new(provider)),
        Arc::new(ToolRegistry::new()),
        Arc::new(mcp),
    );
    let session_id = session_with_user_message(&state, "main-loop-mcp-exec").await;

    let out =
        AcpServer::run_tool_calling_loop(state, &session_id, None, None, None, None).await.unwrap();
    assert_eq!(out, "final");

    let executed = executed.lock().unwrap();
    assert_eq!(executed.len(), 1, "MCP tool routed to the client manager");
    assert_eq!(executed[0].0, "contexts__status");
    assert_eq!(executed[0].1, json!({}));
}

/// Ask mode: MCP tools carry no registry permissions, so they must not
/// trigger a permission prompt — they execute via the client manager.
#[tokio::test]
async fn main_loop_ask_mode_executes_mcp_tool_without_prompting() {
    let tool_call = ToolCall {
        name: "contexts__status".to_string(),
        arguments: json!({}),
        id: Some("call-1".to_string()),
    };
    let mut q = std::collections::VecDeque::new();
    q.push_back(Ok(GenerateResponse {
        text: String::new(),
        tool_calls: vec![tool_call],
        is_finished: false,
        ..Default::default()
    }));
    q.push_back(Ok(text_only_response("final")));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };
    let (mcp, executed) =
        ExecutingMcpClient::new(vec![mcp_tool_info("contexts__status")], json!({"ok": true}));
    let mut state = make_state_with_parts(
        Arc::new(Mutex::new(provider)),
        Arc::new(ToolRegistry::new()),
        Arc::new(mcp),
    );
    state.permissions.mode = crate::config::PermissionMode::Ask;
    let session_id = session_with_user_message(&state, "main-loop-mcp-ask").await;

    let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let prompter =
        ScriptedPrompter { decision: drift_tools::PromptDecision::AllowOnce, asks: asks.clone() };
    let out = AcpServer::run_tool_calling_loop(
        state,
        &session_id,
        None,
        None,
        Some(std::sync::Arc::new(prompter)),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out, "final");

    let executed = executed.lock().unwrap();
    assert_eq!(executed.len(), 1, "MCP tool executed via the client manager");
    assert_eq!(executed[0].0, "contexts__status");
    assert_eq!(
        asks.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "MCP tools have no registry permissions and must not prompt"
    );
}

/// Ask-aware execution path: an MCP tool passed with `Some(&ask)` resolves
/// zero required permissions, prompts nothing, and runs via the manager.
#[tokio::test]
async fn ask_execution_path_runs_mcp_tool_via_manager_without_prompting() {
    let registry: std::sync::Arc<ToolRegistry> = std::sync::Arc::new(ToolRegistry::new());
    let base = drift_core::permissions::PermissionSet::new();
    let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let prompter =
        ScriptedPrompter { decision: drift_tools::PromptDecision::AllowOnce, asks: asks.clone() };
    let overlay = std::sync::Arc::new(tokio::sync::Mutex::new(
        drift_tools::SessionPermissionOverlay::default(),
    ));
    let ask = AskResolution { base: &base, prompter: &prompter, overlay, plan_mode: false };

    let (mcp, executed) =
        ExecutingMcpClient::new(vec![mcp_tool_info("contexts__status")], json!({"ok": true}));
    let mcp: std::sync::Arc<dyn McpClientProvider + Send + Sync> = std::sync::Arc::new(mcp);
    let calls = vec![ToolCall {
        name: "contexts__status".to_string(),
        arguments: json!({}),
        id: Some("c1".to_string()),
    }];
    let r = AcpServer::execute_tool_calls_with_mcp(
        &registry,
        &mcp,
        &calls,
        Some(&ask),
        false,
        None,
        SessionContext::test(),
        Duration::from_secs(1),
        None,
    )
    .await;
    assert!(!r[0].is_error, "MCP call must succeed: {:?}", r[0].content);
    assert_eq!(r[0].content, json!({"ok": true}));
    assert_eq!(executed.lock().unwrap().len(), 1);
    assert_eq!(
        asks.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no permission prompt for MCP tools"
    );
}

#[tokio::test]
async fn execute_acp_session_exposes_mcp_tools_to_provider() {
    let (capturing, captured) = ToolCapturingProvider::new(vec![text_only_response("done")]);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(capturing));
    let mcp = RecordingMcpClient::new(vec![mcp_tool_info("contexts__status")]);
    let state = make_state_with_parts(provider, Arc::new(ToolRegistry::new()), Arc::new(mcp));
    let session_id = DriftSessionId("parent-mcp-tools".to_string());

    let step = drift_core::workflow::Step {
        id: "acp_step".to_string(),
        step_type: StepType::AcpSession,
        config: json!({ "prompt": "Hello" }),
        transitions: vec![],
    };

    let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
    assert!(result.is_ok());
    assert!(result.unwrap().success);

    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let names = calls[0].as_ref().expect("tools passed to provider");
    assert!(
        names.contains(&"contexts__status".to_string()),
        "mcp tool exposed in sub-session step: {:?}",
        names
    );
}
