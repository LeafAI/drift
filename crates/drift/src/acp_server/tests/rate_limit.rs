use super::*;

#[test]
fn rate_limit_backoff_is_base2_capped_at_4s() {
    assert_eq!(rate_limit_backoff(1), Duration::from_secs(1));
    assert_eq!(rate_limit_backoff(2), Duration::from_secs(2));
    assert_eq!(rate_limit_backoff(3), Duration::from_secs(4));
    assert_eq!(rate_limit_backoff(4), Duration::from_secs(4));
    assert_eq!(rate_limit_backoff(100), Duration::from_secs(4));
}

#[test]
fn transient_backoff_is_base2_capped_at_1s() {
    assert_eq!(transient_backoff(1), Duration::from_millis(250));
    assert_eq!(transient_backoff(2), Duration::from_millis(500));
    assert_eq!(transient_backoff(3), Duration::from_millis(1000));
    assert_eq!(transient_backoff(4), Duration::from_millis(1000));
    assert_eq!(transient_backoff(100), Duration::from_millis(1000));
}

#[tokio::test]
async fn transient_provider_failure_is_retried_and_the_turn_recovers() {
    // The reported bug: a bodyless mid-stream 400 ended the turn and the
    // user had to type "continue". It must now be retried automatically
    // with the identical history, and the turn completes normally.
    let transient = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
        details: "streaming failed: Invalid status code: 400 Bad Request".to_string(),
        status_code: Some(reqwest::StatusCode::BAD_REQUEST),
    });
    let provider = QueueProvider {
        results: std::sync::Mutex::new(
            vec![Err(transient), Ok(text_only_response("recovered without user intervention"))]
                .into(),
        ),
    };
    let state = make_state_with_parts(
        Arc::new(Mutex::new(provider)) as Arc<Mutex<dyn TextGenerator>>,
        Arc::new(ToolRegistry::new()),
        Arc::new(McpClientManager::new()),
    );
    let sid = session_with_user_message(&state, "transient-retry").await;

    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None)
        .await
        .expect("transient failure must be retried, not surfaced");
    assert_eq!(out, "recovered without user intervention");
}

#[tokio::test]
async fn exhausted_transient_retries_surface_with_retry_context() {
    // Regression: a ChatGPT/OpenAI-backend request that fails
    // identically on every attempt (e.g. an expired/invalidated
    // credential returning a bodyless mid-stream rejection each time)
    // previously surfaced as a bare, context-free error after silently
    // burning all `MAX_TRANSIENT_RETRIES` attempts -- indistinguishable
    // from a single one-off failure. It must now say retries were
    // exhausted and hint at a persistent (not transient) cause.
    let identical_failure = || {
        DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "streaming failed: Invalid status code: 400 Bad Request".to_string(),
            status_code: Some(reqwest::StatusCode::BAD_REQUEST),
        })
    };
    let provider = QueueProvider {
        results: std::sync::Mutex::new(
            vec![
                Err(identical_failure()),
                Err(identical_failure()),
                Err(identical_failure()),
                Err(identical_failure()),
            ]
            .into(),
        ),
    };
    let state = make_state_with_parts(
        Arc::new(Mutex::new(provider)) as Arc<Mutex<dyn TextGenerator>>,
        Arc::new(ToolRegistry::new()),
        Arc::new(McpClientManager::new()),
    );
    let sid = session_with_user_message(&state, "exhausted-transient-retries").await;

    let err = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None)
        .await
        .expect_err("every attempt failed identically; must surface, not loop forever");
    let msg = err.to_string();
    assert!(msg.contains("all 4 attempts"), "got: {msg}");
    assert!(msg.contains("persistent"), "got: {msg}");
}

#[tokio::test]
async fn a_permanent_provider_error_is_not_retried() {
    // A plain (non-streaming) 400 is the malformed-request signal: it
    // must surface immediately rather than burning retries.
    let permanent = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
        details: "invalid tool schema".to_string(),
        status_code: Some(reqwest::StatusCode::BAD_REQUEST),
    });
    let provider = QueueProvider {
        results: std::sync::Mutex::new(
            vec![Err(permanent), Ok(text_only_response("should never be reached"))].into(),
        ),
    };
    let state = make_state_with_parts(
        Arc::new(Mutex::new(provider)) as Arc<Mutex<dyn TextGenerator>>,
        Arc::new(ToolRegistry::new()),
        Arc::new(McpClientManager::new()),
    );
    let sid = session_with_user_message(&state, "permanent-no-retry").await;

    let err = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None)
        .await
        .expect_err("a permanent 400 must not be retried");
    assert!(err.to_string().contains("invalid tool schema"), "got: {err}");
}

#[tokio::test]
async fn http_429_response_maps_to_structured_rate_limit_error() {
    // A real HTTP 429 from an anthropic-compatible endpoint surfaces as a
    // structured error carrying the status code — detected by status, not
    // by parsing the body text.
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(
            ResponseTemplate::new(429)
                .set_body_string(r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#),
        )
        .mount(&mock_server)
        .await;

    let config = DriftProviderConfig::new("anthropic-compatible", "test-model")
        .with_api_key("test-key")
        .with_base_url(mock_server.uri());
    let mut provider = DriftProvider::new(config).unwrap();

    let err = provider
        .generate_text_with_tools(vec![aisdk::core::messages::Message::User("hi".into())], None)
        .await
        .unwrap_err();
    assert_eq!(
        drift_provider::http_status(&err),
        Some(reqwest::StatusCode::TOO_MANY_REQUESTS),
        "expected structured 429, got: {err}"
    );
    assert!(drift_provider::is_rate_limited(&err));
}

#[tokio::test]
async fn rate_limit_notice_always_shown_and_no_retry_without_nudge() {
    use aisdk::core::messages::Message;
    // An HTTP 429 always emits a client-visible notice with the model and
    // provider detail — even with no `{429}` nudge configured. Without the
    // nudge the turn still fails as before: no automatic retry.
    let mut q = std::collections::VecDeque::new();
    q.push_back(Err(rate_limit_err()));
    // A (wrong) auto-retry would consume this sentinel instead of failing.
    q.push_back(Ok(ok_text("must never be reached")));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };

    let session_manager = SessionManager::new();
    let session = session_manager.create_session("t".to_string()).await;
    let sid = session.id;

    let state = ServerState {
        resolved_path: None,
        provider_config: None,
        provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
            as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
        tool_registry: std::sync::Arc::new(ToolRegistry::new()),
        mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
        session_manager: session_manager.clone(),
        acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
        workflow_definition: None,
        preload_session_id: None,
        stream: false,
        compaction: CompactionConfig {
            enabled: false,
            keep_recent_messages: 2,
            max_rounds: 2,
            ..Default::default()
        },
        context_window: 0,
        cancellations: Default::default(),
        connections: Default::default(),
        turn_timeout: None,
        model: Arc::new(tokio::sync::RwLock::new("kimi-k2".to_string())),
        api_key_suffix: Arc::new(tokio::sync::RwLock::new(None)),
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
        provider_overrides: Default::default(),
        config: std::sync::Arc::new(crate::config::DriftConfig::default()),
    };

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let res = AcpServer::run_tool_calling_loop(state, &sid, None, Some(tx), None, None).await;
    let err = res.expect_err("a 429 without a {429} nudge must fail the turn");
    assert!(err.to_string().contains("429"), "error must carry the 429 detail: {err}");

    // The notice names the model and includes the provider's message.
    let thoughts = drain_thought_texts(&mut rx);
    assert!(
        thoughts.iter().any(|t| t.contains("429")
            && t.contains("kimi-k2")
            && t.contains("rate limit exceeded, please slow down")),
        "expected a 429 notice with model and detail, got {thoughts:?}"
    );

    // No prompt was auto-injected behind the user's back.
    let msgs = session_manager.get_messages(&sid).await.unwrap();
    assert!(
        !msgs.iter().any(|m| matches!(m, Message::User(_))),
        "no auto-injected user message expected, got {msgs:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn rate_limit_nudge_retries_with_exponential_backoff() {
    use aisdk::core::messages::Message;
    // With `/nudge {429} ...` set, four consecutive 429s back off 1s, 2s,
    // 4s, 4s (base 2, capped at 4s), each retry re-sending the configured
    // prompt, and the fifth attempt succeeds. Every 429 also emits the
    // always-on notice.
    let mut q = std::collections::VecDeque::new();
    for _ in 0..4 {
        q.push_back(Err(rate_limit_err()));
    }
    q.push_back(Ok(ok_text("done")));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };

    let session_manager = SessionManager::new();
    let session = session_manager.create_session("t".to_string()).await;
    let sid = session.id;
    session_manager
        .set_nudge(
            &sid,
            drift_core::NudgeConfig {
                condition: drift_core::NudgeCondition::RateLimited,
                prompt: "[429-nudge] retry now".into(),
                timeout_secs: None,
            },
        )
        .await;

    let state = ServerState {
        resolved_path: None,
        provider_config: None,
        provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
            as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
        tool_registry: std::sync::Arc::new(ToolRegistry::new()),
        mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
        session_manager: session_manager.clone(),
        acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
        workflow_definition: None,
        preload_session_id: None,
        stream: false,
        compaction: CompactionConfig {
            enabled: false,
            keep_recent_messages: 2,
            max_rounds: 2,
            ..Default::default()
        },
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
        provider_overrides: Default::default(),
        config: std::sync::Arc::new(crate::config::DriftConfig::default()),
    };

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let started = tokio::time::Instant::now();
    let out =
        AcpServer::run_tool_calling_loop(state, &sid, None, Some(tx), None, None).await.unwrap();
    assert_eq!(out, "done");

    // 1 + 2 + 4 + 4 seconds of (virtual, auto-advanced) backoff.
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(11) && waited < Duration::from_secs(12),
        "expected ~11s of backoff, waited {waited:?}"
    );

    // Each retry re-sent the configured prompt and emitted a notice.
    let msgs = session_manager.get_messages(&sid).await.unwrap();
    let nudges = msgs
        .iter()
        .filter(|m| matches!(m, Message::User(u) if u.content.contains("[429-nudge]")))
        .count();
    assert_eq!(nudges, 4, "expected a nudge per 429, got {nudges}");
    let notices = drain_thought_texts(&mut rx).iter().filter(|t| t.contains("429")).count();
    assert_eq!(notices, 4, "expected a notice per 429, got {notices}");
}

#[tokio::test(start_paused = true)]
async fn rate_limit_counter_resets_after_successful_generation() {
    // A completed generation between two 429s resets the backoff: both
    // waits are 1s (total 2s), not 1s + 2s. The mid-turn success is a plan
    // `close` call, which keeps the same turn running.
    let close = GenerateResponse {
        provider_replay: None,
        text: String::new(),
        tool_calls: vec![ToolCall {
            name: drift_tools::PLAN_TOOL_NAME.into(),
            arguments: serde_json::json!({"op": "close", "id": 1}),
            id: Some("p1".into()),
        }],
        tool_results: vec![ToolResult {
            name: drift_tools::PLAN_TOOL_NAME.into(),
            content: serde_json::json!({ "note": "intercepted" }),
            is_error: false,
            id: Some("p1".into()),
        }],
        is_finished: false,
        truncated: false,
        reasoning_content: None,
        usage: None,
        model_used: None,
    };
    let mut q = std::collections::VecDeque::new();
    q.push_back(Err(rate_limit_err()));
    q.push_back(Ok(close));
    q.push_back(Err(rate_limit_err()));
    q.push_back(Ok(ok_text("done")));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };

    let session_manager = SessionManager::new();
    let session = session_manager.create_session("t".to_string()).await;
    let sid = session.id;
    session_manager
        .apply_plan_op(&sid, drift_core::plan::PlanOp::Add { content: "y".into(), order: None })
        .await
        .unwrap();
    session_manager
        .set_nudge(
            &sid,
            drift_core::NudgeConfig {
                condition: drift_core::NudgeCondition::RateLimited,
                prompt: "[429-nudge] retry now".into(),
                timeout_secs: None,
            },
        )
        .await;

    let state = ServerState {
        resolved_path: None,
        provider_config: None,
        provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
            as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
        tool_registry: std::sync::Arc::new(ToolRegistry::new()),
        mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
        session_manager: session_manager.clone(),
        acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
        workflow_definition: None,
        preload_session_id: None,
        stream: false,
        compaction: CompactionConfig {
            enabled: false,
            keep_recent_messages: 2,
            max_rounds: 2,
            ..Default::default()
        },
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
        provider_overrides: Default::default(),
        config: std::sync::Arc::new(crate::config::DriftConfig::default()),
    };

    let started = tokio::time::Instant::now();
    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "done");

    // Reset counter ⇒ 1s + 1s. Without the reset this would be 1s + 2s.
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(2) && waited < Duration::from_secs(3),
        "expected ~2s of backoff (counter reset), waited {waited:?}"
    );
}
