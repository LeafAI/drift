use super::*;

#[tokio::test]
async fn nudge_enabled_reprompts_until_plan_closed() {
    use aisdk::core::messages::Message;
    use drift_provider::{GenerateResponse, ToolCall, ToolResult};
    // With `/nudge {plan-not-empty} ...` set, every no-tool-call turn is
    // nudged with the user's prompt — the loop keeps re-querying while
    // items remain open. Here three consecutive no-progress turns each get
    // the nudge, the fourth turn closes the item (progress), and the fifth
    // turn ends the turn because the condition no longer holds. This
    // proves nudging repeats (not once) and stops once the plan empties.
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
    q.push_back(Ok(ok_text("keep")));
    q.push_back(Ok(ok_text("keep")));
    q.push_back(Ok(ok_text("keep")));
    q.push_back(Ok(close));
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
                condition: drift_core::NudgeCondition::PlanNotEmpty,
                prompt: "[custom-nudge] finish the plan".into(),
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

    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    // The turn ended only after the item was closed — on the "done" turn.
    assert_eq!(out, "done");

    // Three consecutive no-progress turns each got the configured prompt.
    let msgs = session_manager.get_messages(&sid).await.unwrap();
    let nudges = msgs
        .iter()
        .filter(|m| matches!(m, Message::User(u) if u.content.contains("[custom-nudge]")))
        .count();
    assert_eq!(nudges, 3, "expected a nudge on every stall, got {nudges}");

    // No open items remain — closing the item is what let the turn end.
    assert!(!session_manager.has_open_plan_items(&sid).await);
}

#[tokio::test]
async fn no_nudge_configured_ends_turn_silently_with_open_plan() {
    // The old always-on behavior is gone: with no `/nudge` configured at
    // all, a no-tool-call turn with open plan items simply ends on the
    // first response instead of being auto-re-prompted.
    let mut q = std::collections::VecDeque::new();
    q.push_back(Ok(ok_text("waiting for your confirmation")));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };

    let session_manager = SessionManager::new();
    let session = session_manager.create_session("t".to_string()).await;
    let sid = session.id;
    session_manager
        .apply_plan_op(&sid, drift_core::plan::PlanOp::Add { content: "y".into(), order: None })
        .await
        .unwrap();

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

    // A single queued response and no panic: the turn ends immediately,
    // it never re-queries for a nudge that was never configured.
    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "waiting for your confirmation");
    assert!(session_manager.has_open_plan_items(&sid).await);
}

#[tokio::test]
async fn plan_not_empty_once_nudge_fires_once_then_ends_turn_with_open_plan() {
    use aisdk::core::messages::Message;
    // With `/nudge plan-not-empty-once` explicitly configured, a
    // no-tool-call turn with open plan items gets the built-in one-shot
    // continuation prompt, inviting the model to say so explicitly if
    // it's intentionally waiting on the user. If it repeats that it's
    // waiting, the turn ends normally on the second response — the
    // continuation fires at most once per turn, never twice.
    let mut q = std::collections::VecDeque::new();
    q.push_back(Ok(ok_text("checking something")));
    q.push_back(Ok(ok_text("waiting for your confirmation")));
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
                condition: drift_core::NudgeCondition::PlanNotEmptyOnce,
                prompt: DEFAULT_PLAN_CONTINUATION_PROMPT.to_string(),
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

    // The second queued response ends the turn; if drift nudged more than
    // once, the loop would re-query an empty queue and panic/err instead.
    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "waiting for your confirmation");

    // The plan is untouched and still open, and exactly one auto-injected
    // continuation prompt was sent — not zero (silent stop), not repeated
    // (which would ignore the model's second "waiting" response).
    assert!(session_manager.has_open_plan_items(&sid).await);
    let msgs = session_manager.get_messages(&sid).await.unwrap();
    let continuations = msgs
        .iter()
        .filter(|m| matches!(m, Message::User(u) if u.content == DEFAULT_PLAN_CONTINUATION_PROMPT))
        .count();
    assert_eq!(continuations, 1, "expected exactly one default continuation, got {msgs:?}");
}

/// A `plan` close call plus its pre-executed placeholder result, closing
/// item 1 so the plan-not-empty condition stops holding.
fn plan_close_response() -> GenerateResponse {
    GenerateResponse {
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
    }
}

/// ServerState wired to the given provider, no turn timeout, compaction off.
fn nudge_test_state(
    provider: std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
    session_manager: &SessionManager,
) -> ServerState {
    ServerState {
        resolved_path: None,
        provider_config: None,
        provider,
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
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_nudges_stop_after_three_silent_attempts() {
    let queue = (0..3)
        .map(|_| (Duration::from_secs(3600), Ok(ok_text("discarded"))))
        .collect::<std::collections::VecDeque<_>>();
    let provider = DelayedQueueProvider { results: std::sync::Mutex::new(queue) };
    let manager = SessionManager::new();
    let sid = manager.create_session("bounded nudge".into()).await.id;
    manager
        .apply_plan_op(
            &sid,
            drift_core::plan::PlanOp::Add { content: "unfinished".into(), order: None },
        )
        .await
        .unwrap();
    manager
        .set_nudge(
            &sid,
            drift_core::NudgeConfig {
                condition: drift_core::NudgeCondition::PlanNotEmpty,
                prompt: "continue".into(),
                timeout_secs: Some(10),
            },
        )
        .await;
    let state = nudge_test_state(Arc::new(tokio::sync::Mutex::new(provider)), &manager);
    let result =
        AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert!(result.contains("3 consecutive inactivity timeouts"), "{result}");
    assert!(manager.has_open_plan_items(&sid).await);
    let messages = manager.get_messages(&sid).await.unwrap();
    assert_eq!(
        messages
            .iter()
            .filter(|m| matches!(m, Message::User(u) if u.content == "continue"))
            .count(),
        2
    );
}

#[tokio::test(start_paused = true)]
async fn plan_nudge_timeout_cancels_silent_generation_and_reprompts() {
    use aisdk::core::messages::Message;
    // With `/nudge plan-not-empty:60 ...` set and the plan open, a
    // generation that stays silent past 60s (virtual time) is cancelled and
    // the configured prompt is sent as a fresh request — the loop never
    // waits out the hung call. The re-query then closes the plan and ends.
    let mut q = std::collections::VecDeque::new();
    q.push_back((Duration::from_secs(3600), Ok(ok_text("hung — must be cancelled"))));
    q.push_back((Duration::ZERO, Ok(plan_close_response())));
    q.push_back((Duration::ZERO, Ok(ok_text("done"))));
    let provider = DelayedQueueProvider { results: std::sync::Mutex::new(q) };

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
                condition: drift_core::NudgeCondition::PlanNotEmpty,
                prompt: "[timeout-nudge] still working?".into(),
                timeout_secs: Some(60),
            },
        )
        .await;

    let state =
        nudge_test_state(std::sync::Arc::new(tokio::sync::Mutex::new(provider)), &session_manager);

    let started = tokio::time::Instant::now();
    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "done");

    // The hung call was cut at the 60s window, not awaited for 3600s.
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(60) && waited < Duration::from_secs(120),
        "expected the 60s window to cut the hung call, waited {waited:?}"
    );

    // Exactly one cancellation happened, injecting the configured prompt.
    let msgs = session_manager.get_messages(&sid).await.unwrap();
    let nudges = msgs
        .iter()
        .filter(|m| matches!(m, Message::User(u) if u.content.contains("[timeout-nudge]")))
        .count();
    assert_eq!(nudges, 1, "expected one timeout nudge, got {nudges}");
    assert!(!session_manager.has_open_plan_items(&sid).await);
}

#[tokio::test(start_paused = true)]
async fn plan_nudge_without_timeout_does_not_cancel_slow_generation() {
    use aisdk::core::messages::Message;
    // The suffix-less `/nudge plan-not-empty ...` keeps its original
    // semantics: no per-request window, so even a very slow generation is
    // awaited to completion rather than cancelled.
    let mut q = std::collections::VecDeque::new();
    q.push_back((Duration::from_secs(7200), Ok(plan_close_response())));
    q.push_back((Duration::ZERO, Ok(ok_text("done"))));
    let provider = DelayedQueueProvider { results: std::sync::Mutex::new(q) };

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
                condition: drift_core::NudgeCondition::PlanNotEmpty,
                prompt: "[stall-nudge] keep going".into(),
                timeout_secs: None,
            },
        )
        .await;

    let state =
        nudge_test_state(std::sync::Arc::new(tokio::sync::Mutex::new(provider)), &session_manager);

    let started = tokio::time::Instant::now();
    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "done");

    // The slow call ran to completion — nothing cut it short.
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(7200),
        "expected the slow call to be awaited in full, waited {waited:?}"
    );

    // And no prompt was injected: the turn never stalled or timed out.
    let msgs = session_manager.get_messages(&sid).await.unwrap();
    assert!(
        !msgs.iter().any(|m| matches!(m, Message::User(_))),
        "no auto-injected user message expected, got {msgs:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn plan_and_rate_limit_nudges_coexist_independently() {
    use aisdk::core::messages::Message;
    // One session holds both nudges at once: a 429 triggers the rate-limit
    // nudge (backoff + its prompt), and a later no-tool-call stall with the
    // plan still open triggers the plan-not-empty nudge — each firing with
    // its own prompt, neither clobbering the other.
    let mut q = std::collections::VecDeque::new();
    q.push_back(Err(rate_limit_err()));
    q.push_back(Ok(ok_text("stalling with the plan open")));
    q.push_back(Ok(plan_close_response()));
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
                condition: drift_core::NudgeCondition::PlanNotEmpty,
                prompt: "[plan-nudge] finish the plan".into(),
                timeout_secs: None,
            },
        )
        .await;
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

    let state =
        nudge_test_state(std::sync::Arc::new(tokio::sync::Mutex::new(provider)), &session_manager);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let out =
        AcpServer::run_tool_calling_loop(state, &sid, None, Some(tx), None, None).await.unwrap();
    assert_eq!(out, "done");

    // Each condition fired exactly once, with its own prompt.
    let msgs = session_manager.get_messages(&sid).await.unwrap();
    let count = |needle: &str| {
        msgs.iter().filter(|m| matches!(m, Message::User(u) if u.content.contains(needle))).count()
    };
    assert_eq!(count("[429-nudge]"), 1, "expected one 429 nudge");
    assert_eq!(count("[plan-nudge]"), 1, "expected one plan nudge");

    // The 429 notice was still emitted alongside the coexisting configs.
    let notices = drain_thought_texts(&mut rx).iter().filter(|t| t.contains("429")).count();
    assert_eq!(notices, 1, "expected one 429 notice, got {notices}");
}

fn tool_free_continuation_fixture() -> (ServerState, Arc<Mutex<MockProvider>>) {
    let mock = Arc::new(Mutex::new(MockProvider::new(vec![
        text_only_response("answer before continuation"),
        text_only_response("final answer"),
    ])));
    let state = make_state_with_parts(
        Arc::new(Mutex::new(mock.clone())),
        Arc::new(ToolRegistry::new()),
        Arc::new(McpClientManager::new()),
    );
    (state, mock)
}

async fn assert_tool_free_continuation_history(
    state: ServerState,
    mock: Arc<Mutex<MockProvider>>,
    sid: DriftSessionId,
    continuation: &str,
) {
    let manager = state.session_manager.clone();
    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "final answer");
    let request = mock.lock().await.last_messages().cloned().unwrap();
    let prior = request.iter().position(|message| {
            matches!(message, Message::Assistant(a) if matches!(&a.content, LanguageModelResponseContentType::Text(t) if t == "answer before continuation"))
        }).expect("next request must contain the prior assistant answer");
    assert!(
        matches!(&request[prior + 1], Message::User(u) if u.content == continuation),
        "continuation must follow the saved assistant answer: {request:?}"
    );
    let saved = manager.get_messages(&sid).await.unwrap();
    for answer in ["answer before continuation", "final answer"] {
        assert_eq!(
                saved.iter().filter(|message| {
                    matches!(message, Message::Assistant(a) if matches!(&a.content, LanguageModelResponseContentType::Text(t) if t == answer))
                }).count(),
                1,
                "each assistant answer must be saved exactly once: {saved:?}"
            );
    }
}

#[tokio::test]
async fn tool_free_answer_saved_before_plan_once_continuation() {
    let (state, mock) = tool_free_continuation_fixture();
    let sid = session_with_user_message(&state, "tool-free-plan-once-history").await;
    state
        .session_manager
        .apply_plan_op(
            &sid,
            drift_core::plan::PlanOp::Add { content: "unfinished task".into(), order: None },
        )
        .await
        .unwrap();
    state
        .session_manager
        .set_nudge(
            &sid,
            drift_core::NudgeConfig {
                condition: drift_core::NudgeCondition::PlanNotEmptyOnce,
                prompt: DEFAULT_PLAN_CONTINUATION_PROMPT.into(),
                timeout_secs: None,
            },
        )
        .await;
    assert_tool_free_continuation_history(state, mock, sid, DEFAULT_PLAN_CONTINUATION_PROMPT).await;
}

#[tokio::test]
async fn tool_free_answer_saved_before_stop_hook_continuation() {
    let marker_dir = tempfile::tempdir().unwrap();
    let marker = marker_dir.path().join("stop-ran");
    let (base, mock) = tool_free_continuation_fixture();
    let state = ServerState {
        resolved_path: None,
        hooks: hooks_config_for(
            "Stop",
            None,
            &format!(
                "cat >/dev/null; if [ ! -e '{}' ]; then touch '{}'; \
                     echo 'finish the answer' >&2; exit 2; fi",
                marker.display(),
                marker.display(),
            ),
        ),
        ..base
    };
    let sid = session_with_user_message(&state, "tool-free-stop-history").await;
    assert_tool_free_continuation_history(state, mock, sid, "finish the answer").await;
}

#[tokio::test]
async fn tool_free_normal_answer_saved_exactly_once() {
    let mock = MockProvider::new(vec![text_only_response("normal final answer")]);
    let state = make_state_with_parts(
        Arc::new(Mutex::new(mock)),
        Arc::new(ToolRegistry::new()),
        Arc::new(McpClientManager::new()),
    );
    let sid = session_with_user_message(&state, "tool-free-normal-history").await;
    let manager = state.session_manager.clone();
    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "normal final answer");
    let saved = manager.get_messages(&sid).await.unwrap();
    assert_eq!(saved.iter().filter(|message| {
            matches!(message, Message::Assistant(a) if matches!(&a.content, LanguageModelResponseContentType::Text(t) if t == "normal final answer"))
        }).count(), 1);
}
