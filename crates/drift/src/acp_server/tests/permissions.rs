use super::*;

fn ask_registry() -> std::sync::Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    registry.register("file_read", AskFsReadTool);
    // Strict base: empty allow -> every fs:read:<path> is a gap (Ask).
    registry.set_permissions(drift_core::permissions::PermissionSet::new());
    std::sync::Arc::new(registry)
}

fn read_call() -> drift_provider::ToolCall {
    drift_provider::ToolCall {
        id: Some("c1".into()),
        name: "file_read".into(),
        arguments: serde_json::json!({ "path": "/p/a.rs" }),
    }
}

#[tokio::test]
async fn ask_allow_once_executes_and_does_not_cache() {
    let registry = ask_registry();
    let base = drift_core::permissions::PermissionSet::new();
    let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let prompter =
        ScriptedPrompter { decision: drift_tools::PromptDecision::AllowOnce, asks: asks.clone() };
    let overlay = std::sync::Arc::new(tokio::sync::Mutex::new(
        drift_tools::SessionPermissionOverlay::default(),
    ));
    let ask = AskResolution {
        base: &base,
        prompter: &prompter,
        overlay: overlay.clone(),
        plan_mode: false,
    };

    let calls = vec![read_call()];
    let r1 =
        AcpServer::execute_tool_calls(&registry, &calls, Some(&ask), SessionContext::test()).await;
    assert!(!r1[0].is_error);
    assert_eq!(r1[0].content, serde_json::json!("file-contents"));
    // Allow-once is not cached: a second turn asks again.
    let r2 =
        AcpServer::execute_tool_calls(&registry, &calls, Some(&ask), SessionContext::test()).await;
    assert!(!r2[0].is_error);
    assert_eq!(asks.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn ask_allow_always_suppresses_reask_for_same_permission() {
    let registry = ask_registry();
    let base = drift_core::permissions::PermissionSet::new();
    let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let prompter =
        ScriptedPrompter { decision: drift_tools::PromptDecision::AllowAlways, asks: asks.clone() };
    let overlay = std::sync::Arc::new(tokio::sync::Mutex::new(
        drift_tools::SessionPermissionOverlay::default(),
    ));
    let ask = AskResolution {
        base: &base,
        prompter: &prompter,
        overlay: overlay.clone(),
        plan_mode: false,
    };

    let calls = vec![read_call()];
    let _ =
        AcpServer::execute_tool_calls(&registry, &calls, Some(&ask), SessionContext::test()).await;
    let _ =
        AcpServer::execute_tool_calls(&registry, &calls, Some(&ask), SessionContext::test()).await;
    assert_eq!(asks.load(std::sync::atomic::Ordering::SeqCst), 1, "same exact perm not re-asked");

    // A different path is a different gap -> asks again.
    let other = drift_provider::ToolCall {
        id: Some("c2".into()),
        name: "file_read".into(),
        arguments: serde_json::json!({ "path": "/p/b.rs" }),
    };
    let _ = AcpServer::execute_tool_calls(&registry, &[other], Some(&ask), SessionContext::test())
        .await;
    assert_eq!(asks.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn ask_reject_once_yields_permission_error_without_executing() {
    let registry = ask_registry();
    let base = drift_core::permissions::PermissionSet::new();
    let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let prompter = ScriptedPrompter {
        decision: drift_tools::PromptDecision::RejectOnce(None),
        asks: asks.clone(),
    };
    let overlay = std::sync::Arc::new(tokio::sync::Mutex::new(
        drift_tools::SessionPermissionOverlay::default(),
    ));
    let ask = AskResolution { base: &base, prompter: &prompter, overlay, plan_mode: false };

    let calls = vec![read_call()];
    let r =
        AcpServer::execute_tool_calls(&registry, &calls, Some(&ask), SessionContext::test()).await;
    assert!(r[0].is_error);
    assert!(r[0].content.to_string().contains("permission"));
    assert_eq!(asks.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn ask_reject_once_and_reject_always_yield_different_messages() {
    // Reject once: the model should be told this specific call was
    // declined, not that the permission is gone for the rest of the
    // session — a later, different call to the same tool may still work.
    let registry = ask_registry();
    let base = drift_core::permissions::PermissionSet::new();
    let once_prompter = ScriptedPrompter {
        decision: drift_tools::PromptDecision::RejectOnce(Some("not now".to_string())),
        asks: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let once_overlay = std::sync::Arc::new(tokio::sync::Mutex::new(
        drift_tools::SessionPermissionOverlay::default(),
    ));
    let once_ask = AskResolution {
        base: &base,
        prompter: &once_prompter,
        overlay: once_overlay,
        plan_mode: false,
    };
    let once_result = AcpServer::execute_tool_calls(
        &registry,
        &[read_call()],
        Some(&once_ask),
        SessionContext::test(),
    )
    .await;
    let once_msg = once_result[0].content.to_string();
    assert!(once_msg.contains("not now"), "reason must be surfaced: {once_msg}");
    assert!(
        !once_msg.contains("rest of"),
        "a one-off reject must not claim a permanent denial: {once_msg}"
    );
    assert!(
        !once_msg.contains("Do not retry this exact"),
        "a one-off reject must not claim the exact call can never be retried: {once_msg}"
    );

    // Reject always: the model should be told this is permanent for the
    // session, distinct from the once-only wording above.
    let always_prompter = ScriptedPrompter {
        decision: drift_tools::PromptDecision::RejectAlways(Some("never".to_string())),
        asks: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let always_overlay = std::sync::Arc::new(tokio::sync::Mutex::new(
        drift_tools::SessionPermissionOverlay::default(),
    ));
    let always_ask = AskResolution {
        base: &base,
        prompter: &always_prompter,
        overlay: always_overlay,
        plan_mode: false,
    };
    let always_result = AcpServer::execute_tool_calls(
        &registry,
        &[read_call()],
        Some(&always_ask),
        SessionContext::test(),
    )
    .await;
    let always_msg = always_result[0].content.to_string();
    assert!(always_msg.contains("never"), "reason must be surfaced: {always_msg}");
    assert!(
        always_msg.contains("rest of"),
        "a permanent reject must say so distinctly from a one-off: {always_msg}"
    );
    assert_ne!(once_msg, always_msg, "once vs always must produce distinct messages");
}

/// Registers an approver for `session` the way a real connection does, but
/// without a transport: only the broker's bookkeeping matters here.
fn attach_test_approver(state: &ServerState, session: &str, owner: Option<&str>) {
    struct Silent;
    #[async_trait::async_trait]
    impl
        drift_approval::Channel<
            agent_client_protocol::schema::v1::RequestPermissionRequest,
            agent_client_protocol::schema::v1::RequestPermissionResponse,
        > for Silent
    {
        async fn ask(
            &self,
            _: &str,
            _: drift_approval::ApprovalId,
            _: agent_client_protocol::schema::v1::RequestPermissionRequest,
        ) -> Option<agent_client_protocol::schema::v1::RequestPermissionResponse> {
            std::future::pending().await
        }
        fn withdraw(
            &self,
            _: &str,
            _: &drift_approval::ApprovalId,
            _: &drift_approval::Withdrawal<
                agent_client_protocol::schema::v1::RequestPermissionResponse,
            >,
        ) {
        }
    }
    state.connections.approvals().attach(
        session,
        drift_approval::ChannelId::fresh(),
        owner.map(str::to_string),
        std::sync::Arc::new(Silent),
    );
}

#[tokio::test]
async fn an_unattended_ask_mode_turn_gets_no_prompter_so_gaps_deny_at_once() {
    // The behaviour that must not regress: nobody connected means no
    // interactive prompter, NOT one that waits out the reconnect grace
    // period on every permission gap of an unattended turn.
    let state = make_timeout_server_state();
    let (prompter, user) =
        AcpServer::background_turn_prompters(&state, "nobody-home", PermissionMode::Ask);
    assert!(prompter.is_none() && user.is_none());
}

#[tokio::test]
async fn an_attached_owner_gets_both_prompters_in_ask_mode() {
    let state = make_timeout_server_state();
    attach_test_approver(&state, "s1", None);
    let (prompter, user) = AcpServer::background_turn_prompters(&state, "s1", PermissionMode::Ask);
    assert!(prompter.is_some() && user.is_some());
}

#[tokio::test]
async fn another_users_connection_alone_does_not_count_as_someone_to_ask() {
    let state = make_timeout_server_state();
    state.connections.approvals().claim("s2", &Some("alice".to_string()));
    attach_test_approver(&state, "s2", Some("mallory"));
    let (prompter, user) = AcpServer::background_turn_prompters(&state, "s2", PermissionMode::Ask);
    assert!(
        prompter.is_none() && user.is_none(),
        "a connection that could only ever be refused must not make the turn wait"
    );
}

#[tokio::test]
async fn plan_mode_keeps_its_mutation_block_even_with_nobody_attached() {
    let state = make_timeout_server_state();
    let (prompter, user) =
        AcpServer::background_turn_prompters(&state, "nobody-home", PermissionMode::Plan);
    assert!(prompter.is_some(), "plan mode must still route through its mutation block");
    assert!(user.is_none());
}

#[tokio::test]
async fn modes_that_do_not_prompt_get_no_prompter_even_when_someone_is_attached() {
    let state = make_timeout_server_state();
    attach_test_approver(&state, "s3", None);
    for mode in [PermissionMode::Enforce, PermissionMode::Bypass] {
        let (prompter, user) = AcpServer::background_turn_prompters(&state, "s3", mode);
        assert!(prompter.is_none() && user.is_none(), "{mode:?}");
    }
}

#[test]
fn wakeup_should_prompt_matches_wants_interactive_prompter() {
    // Regression test for the bug where `spawn_scheduled_wakeup` hardcoded
    // `prompter: None`, silently downgrading an interactive permission
    // mode to a deny-every-gap enforce policy for any tool call made
    // during a scheduled-wakeup re-entry. The gating condition must match
    // the foreground `session/prompt` path exactly: prompt in every mode
    // that wants an interactive prompter (`Ask`, `Plan`, `AutoApprove`),
    // never in `Enforce` or `Bypass`.
    use crate::config::PermissionMode;
    assert!(AcpServer::wakeup_should_prompt(PermissionMode::Ask));
    assert!(AcpServer::wakeup_should_prompt(PermissionMode::Plan));
    assert!(AcpServer::wakeup_should_prompt(PermissionMode::AutoApprove));
    assert!(!AcpServer::wakeup_should_prompt(PermissionMode::Enforce));
    assert!(!AcpServer::wakeup_should_prompt(PermissionMode::Bypass));
}

#[tokio::test]
async fn loop_invokes_prompter_when_provider_returns_empty_tool_results() {
    // Reproduces the minimax/anthropic-compatible case: the provider returns
    // tool_calls with EMPTY tool_results, so run_tool_calling_loop must run
    // the ask flow (prompter invoked) instead of denying via execute_checked.
    use drift_provider::{GenerateResponse, ToolCall};

    let first = GenerateResponse {
        provider_replay: None,
        text: String::new(),
        tool_calls: vec![ToolCall {
            name: "file_read".into(),
            arguments: json!({ "path": "/p/a.rs" }),
            id: Some("call-1".into()),
        }],
        tool_results: Vec::new(),
        is_finished: false,
        truncated: false,
        usage: None,
        reasoning_content: None,
        model_used: None,
    };
    let final_resp = GenerateResponse { text: "done".into(), ..Default::default() };
    let mock = MockProvider::new(vec![first, final_resp]);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));

    // ask_registry(): file_read requiring fs:read:<path>, strict empty policy.
    let registry = ask_registry();
    let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let prompter: Arc<dyn drift_tools::PermissionPrompter> = Arc::new(ScriptedPrompter {
        decision: drift_tools::PromptDecision::AllowOnce,
        asks: asks.clone(),
    });

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: registry,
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
        permissions: crate::acp_permission::PermissionRuntime::new(
            crate::config::PermissionMode::Ask,
            drift_core::permissions::PermissionSet::new(),
        ),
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
    let session_id = DriftSessionId("ask-loop-test".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;
    state.session_manager.add_message(&session_id, Message::User("read it".into())).await.unwrap();

    let out = AcpServer::run_tool_calling_loop(
        state.clone(),
        &session_id,
        None,
        None,
        Some(prompter),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out, "done");
    assert_eq!(
        asks.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "prompter must be invoked for the fs:read gap"
    );
}

#[tokio::test]
async fn loop_reuses_inline_result_for_mcp_tool_in_ask_mode() {
    // Reproduces the ask-mode MCP regression: an MCP tool
    // (`contexts__execute_tool`) lives only in the LLM tool list, never in
    // `state.tool_registry`. aisdk executes it inline and returns its
    // result in `tool_results`. In ask mode the loop must REUSE that inline
    // result, not re-run it through the registry (which yields
    // "Tool not found: contexts__execute_tool") and must NOT prompt for it
    // (it's not a permission gap).
    use drift_provider::{GenerateResponse, ToolCall, ToolResult};

    let mcp_output = json!({ "pages": ["about:blank"] });
    let first = GenerateResponse {
        provider_replay: None,
        text: String::new(),
        tool_calls: vec![ToolCall {
            name: "contexts__execute_tool".into(),
            arguments: json!({ "server": "chrome", "tool": "list_pages" }),
            id: Some("mcp-1".into()),
        }],
        tool_results: vec![ToolResult {
            name: "contexts__execute_tool".into(),
            content: mcp_output.clone(),
            is_error: false,
            id: Some("mcp-1".into()),
        }],
        is_finished: false,
        truncated: false,
        usage: None,
        reasoning_content: None,
        model_used: None,
    };
    let final_resp = GenerateResponse { text: "done".into(), ..Default::default() };
    let mock = MockProvider::new(vec![first, final_resp]);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));

    // ask_registry() does NOT contain `contexts__execute_tool`, mirroring
    // production where MCP tools are absent from the built-in registry.
    let registry = ask_registry();
    let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let prompter: Arc<dyn drift_tools::PermissionPrompter> = Arc::new(ScriptedPrompter {
        decision: drift_tools::PromptDecision::RejectOnce(None),
        asks: asks.clone(),
    });

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: registry,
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
        permissions: crate::acp_permission::PermissionRuntime::new(
            crate::config::PermissionMode::Ask,
            drift_core::permissions::PermissionSet::new(),
        ),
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
    let session_id = DriftSessionId("ask-mcp-reuse-test".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;
    state
        .session_manager
        .add_message(&session_id, Message::User("list pages".into()))
        .await
        .unwrap();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionNotification>();
    let out = AcpServer::run_tool_calling_loop(
        state.clone(),
        &session_id,
        None,
        Some(tx),
        Some(prompter),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out, "done");

    // The MCP tool is not a permission gap: the prompter must not be asked.
    assert_eq!(
        asks.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "an MCP tool must not trigger a permission prompt"
    );

    // The tool result fed back must be the reused inline output, not a
    // "Tool not found" registry error.
    let mut completed: Option<ToolCallUpdate> = None;
    while let Ok(n) = rx.try_recv() {
        if let SessionUpdate::ToolCallUpdate(u) = n.update {
            completed = Some(u);
        }
    }
    let completed = completed.expect("a tool_call_update notification must be emitted");
    assert_eq!(completed.tool_call_id.0.as_ref(), "mcp-1");
    assert_eq!(completed.fields.status, Some(ToolCallStatus::Completed));
    assert_eq!(completed.fields.raw_output, Some(mcp_output));
}

#[tokio::test]
async fn workflow_agent_turn_invokes_prompter_for_permission_gap() {
    // Reproduces the live `drift acp` bug: when a "default" workflow is
    // loaded, prompts run through run_workflow -> execute_agent_turn, which
    // must run the ask flow (prompter invoked) for permission gaps instead
    // of denying via execute_checked ("not in allowed set").
    use drift_provider::{GenerateResponse, ToolCall};

    let first = GenerateResponse {
        provider_replay: None,
        text: String::new(),
        tool_calls: vec![ToolCall {
            name: "file_read".into(),
            arguments: json!({ "path": "/p/a.rs" }),
            id: Some("call-1".into()),
        }],
        tool_results: Vec::new(),
        is_finished: false,
        truncated: false,
        usage: None,
        reasoning_content: None,
        model_used: None,
    };
    let final_resp =
        GenerateResponse { text: "workflow done".into(), is_finished: true, ..Default::default() };
    let mock = MockProvider::new(vec![first, final_resp]);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));

    let registry = ask_registry();
    let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let prompter: Arc<dyn drift_tools::PermissionPrompter> = Arc::new(ScriptedPrompter {
        decision: drift_tools::PromptDecision::AllowOnce,
        asks: asks.clone(),
    });

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: registry,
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
        permissions: crate::acp_permission::PermissionRuntime::new(
            crate::config::PermissionMode::Ask,
            drift_core::permissions::PermissionSet::new(),
        ),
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
name: ask_workflow_test
description: workflow that exercises the ask flow in an agent_turn step
globals:
  tools: [file_read]
  max_tool_iterations: 3
steps:
  - id: agent
    type: agent_turn
    config:
      tools: [file_read]
      max_tool_iterations: 3
    transitions:
      - condition: on_complete
        next: end
"#;
    state.session_manager.create_session_with_id("ask-workflow-test", "t".to_string()).await;
    let wf: WorkflowDefinition = WorkflowDefinition::from_yaml(yaml).unwrap();

    let result = AcpServer::run_workflow(state, "ask-workflow-test", &wf, Some(prompter)).await;

    assert!(result.is_ok(), "workflow should complete: {:?}", result.err());
    assert_eq!(
        asks.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "prompter must be invoked for the fs:read gap on the workflow path"
    );
}

#[tokio::test]
async fn no_ask_resolution_preserves_existing_execution() {
    // ask = None must behave exactly like today (execute_checked, allow-all
    // because the registry has no policy configured -> here we set one).
    let mut registry = ToolRegistry::new();
    registry.register("file_read", AskFsReadTool);
    let mut perms = drift_core::permissions::PermissionSet::new();
    perms.allow("fs:read:*");
    registry.set_permissions(perms);
    let registry = std::sync::Arc::new(registry);

    let calls = vec![read_call()];
    let r = AcpServer::execute_tool_calls(&registry, &calls, None, SessionContext::test()).await;
    assert!(!r[0].is_error);
    assert_eq!(r[0].content, serde_json::json!("file-contents"));
}
