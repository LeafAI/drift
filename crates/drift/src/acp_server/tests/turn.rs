use super::*;

#[tokio::test]
async fn loop_uses_captured_tool_results_without_reexecuting() {
    use drift_provider::{GenerateResponse, ToolCall, ToolResult};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // A counter tool — proves the loop must NOT re-execute when
    // results are already present in response.tool_results.
    struct CounterTool {
        counter: Arc<AtomicUsize>,
    }

    impl DriftTool for CounterTool {
        fn name(&self) -> &str {
            "noop"
        }

        fn description(&self) -> &str {
            "Counts executions"
        }

        fn execute(
            &self,
            _input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
            self.counter.fetch_add(1, Ordering::SeqCst);
            Ok(serde_json::json!({ "ok": true }))
        }
    }

    let counter = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry.register("noop", CounterTool { counter: counter.clone() });

    let first = GenerateResponse {
        provider_replay: None,
        text: String::new(),
        tool_calls: vec![ToolCall {
            name: "noop".into(),
            arguments: serde_json::json!({}),
            id: Some("c1".into()),
        }],
        tool_results: vec![ToolResult {
            name: "noop".into(),
            content: serde_json::json!({ "ok": true }),
            is_error: false,
            id: Some("c1".into()),
        }],
        is_finished: false,
        truncated: false,
        reasoning_content: None,
        usage: None,
        model_used: None,
    };
    let final_resp = GenerateResponse { text: "done".into(), ..Default::default() };

    let mock = MockProvider::new(vec![first, final_resp]);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(registry),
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

    let session_id = DriftSessionId("capture-test".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
    state.session_manager.add_message(&session_id, Message::User("run noop".into())).await.unwrap();

    let out = AcpServer::run_tool_calling_loop(state, &session_id, None, None, None, None)
        .await
        .expect("loop ok");

    assert_eq!(out, "done");
    assert_eq!(
        counter.load(Ordering::SeqCst),
        0,
        "tool registry must not be invoked when results are pre-captured"
    );
}

#[tokio::test]
async fn loop_accumulates_token_usage_into_session() {
    use drift_provider::{GenerateResponse, TokenUsage, ToolCall, ToolResult};

    // `first` carries usage and a pre-captured tool result — the loop
    // forwards the tool result without re-executing, then calls the
    // provider a second time to get `final_resp`.
    let first = GenerateResponse {
        provider_replay: None,
        text: String::new(),
        tool_calls: vec![ToolCall {
            name: "noop".into(),
            arguments: serde_json::json!({}),
            id: Some("u1".into()),
        }],
        tool_results: vec![ToolResult {
            name: "noop".into(),
            content: serde_json::json!({ "ok": true }),
            is_error: false,
            id: Some("u1".into()),
        }],
        is_finished: false,
        truncated: false,
        usage: Some(TokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: 5,
            cache_creation_tokens: 3,
        }),
        model_used: None,
        reasoning_content: None,
    };
    let final_resp = GenerateResponse { text: "done".into(), ..Default::default() };

    let mock = MockProvider::new(vec![first, final_resp]);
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
    let session_id = DriftSessionId("usage-test".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;
    state.session_manager.add_message(&session_id, Message::User("hi".into())).await.unwrap();

    let out = AcpServer::run_tool_calling_loop(state.clone(), &session_id, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(out, "done");

    // Only `first` had usage — `final_resp` had none — so totals come
    // solely from `first`: total = cache_read(5) + cache_creation(3) + output(20) = 28.
    let s = state.session_manager.get_session(&session_id).await.unwrap();
    assert_eq!(s.token_usage.total_tokens, 28);
    assert_eq!(s.token_usage.cache_hit_tokens, 5);
}

#[tokio::test]
async fn cancel_token_signals_pending_waiter() {
    let token = CancelToken::default();
    assert!(!token.is_cancelled());

    let waiter = {
        let token = token.clone();
        tokio::spawn(async move {
            token.cancelled().await;
        })
    };

    // Give the waiter a chance to register, then cancel.
    tokio::task::yield_now().await;
    token.cancel();

    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("cancelled() must resolve after cancel()")
        .expect("waiter task joins cleanly");
    assert!(token.is_cancelled());
}

#[tokio::test]
async fn cancel_token_resolves_when_already_cancelled() {
    let token = CancelToken::default();
    token.cancel();
    // Must return immediately even though cancel happened before the await.
    tokio::time::timeout(Duration::from_millis(200), token.cancelled())
        .await
        .expect("cancelled() resolves when flag already set");
}

#[tokio::test]
async fn handle_cancel_cancels_registered_token() {
    let mock = MockProvider::new(vec![]);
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

    let token = CancelToken::default();
    state.cancellations.lock().await.insert("sess-cancel".to_string(), token.clone());

    AcpServer::handle_cancel(state.clone(), CancelNotification::new(SessionId::new("sess-cancel")))
        .await;
    assert!(token.is_cancelled(), "registered token must be cancelled");

    // Cancelling an unknown session is a harmless no-op.
    AcpServer::handle_cancel(state, CancelNotification::new(SessionId::new("missing"))).await;
}

/// A cancelled turn must end cleanly: the `tokio::select!` both
/// `handle_prompt_request` and chat mode race the turn against resolves to
/// "cancelled", and no partial assistant message is recorded. Exercises
/// the same select pattern with a provider whose response never arrives.
#[tokio::test]
async fn cancelled_turn_exits_without_partial_assistant_message() {
    struct NeverProvider;

    #[async_trait]
    impl TextGenerator for NeverProvider {
        async fn generate_text(
            &mut self,
            _messages: Messages,
        ) -> DriftProviderResult<GenerateResponse> {
            std::future::pending().await
        }
        async fn generate_text_with_tools(
            &mut self,
            _messages: Messages,
            _tools: Option<ToolList>,
        ) -> DriftProviderResult<GenerateResponse> {
            std::future::pending().await
        }
    }

    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(NeverProvider));
    let session_manager = make_session_manager();
    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
        session_manager: session_manager.clone(),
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
    let session_id = DriftSessionId("cancel-mid-turn".to_string());
    session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;
    session_manager.add_message(&session_id, Message::User("hi".into())).await.unwrap();

    let cancel_token = CancelToken::default();
    state.cancellations.lock().await.insert(session_id.0.clone(), cancel_token.clone());

    // Cancel from another task once the turn is in flight, as `/cancel`
    // (via the registry) or a client `session/cancel` would.
    let canceller = {
        let t = cancel_token.clone();
        tokio::spawn(async move { t.cancel() })
    };

    let turn = AcpServer::run_tool_calling_loop(state.clone(), &session_id, None, None, None, None);
    let result = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => None,
        r = turn => Some(r),
    };
    canceller.await.unwrap();

    assert!(result.is_none(), "cancellation must win the race against the turn");
    let messages = session_manager.get_messages(&session_id).await.unwrap();
    assert!(
        !messages.iter().any(|m| matches!(m, Message::Assistant(_))),
        "a cancelled turn must not record a partial assistant message"
    );
}
