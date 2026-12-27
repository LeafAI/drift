use super::*;

#[tokio::test]
async fn schedule_wakeup_fires_and_injects_a_new_user_turn() {
    // The actual bug being fixed: without a real scheduler, the prompt
    // passed to schedule_wakeup is never delivered anywhere. This drives
    // the real background task (spawn_scheduled_wakeup) with a
    // millisecond-scale delay and asserts the prompt was injected as a
    // new user message and a fresh assistant turn ran automatically,
    // with no further external trigger.
    let responses = vec![ok_text("woke up and did the thing")];
    let mock = MockProvider::new(responses);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));
    let session_manager = make_session_manager();
    let session = session_manager.create_session("t".to_string()).await;
    let session_id = session.id.clone();
    session_manager
        .add_message(&session_id, Message::User("original prompt".into()))
        .await
        .unwrap();
    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
        session_manager: session_manager.clone(),
        acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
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

    // A millisecond-scale delay in place of the real [60, 86400]s range so
    // the test doesn't have to wait a full minute — parse_schedule_wakeup
    // itself is covered separately for the actual validated range.
    let wakeup = ScheduledWakeup {
        delay_seconds: 0.01,
        reason: "test".to_string(),
        prompt: "the scheduled wakeup prompt".to_string(),
        recurring: false,
        interval: WakeupInterval::Delay,
        shared_prompts: None,
    };
    AcpServer::spawn_scheduled_wakeup(state.clone(), session_id.clone(), wakeup, None);

    // Poll for the injected prompt to land, bounded so a regression (the
    // task never firing, or never injecting the message) fails the test
    // instead of hanging forever.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let user_texts = loop {
        let messages = session_manager.get_messages(&session_id).await.unwrap();
        let user_texts: Vec<String> = messages
            .iter()
            .filter_map(|m| match m {
                Message::User(u) => Some(u.content.clone()),
                _ => None,
            })
            .collect();
        if user_texts.iter().any(|t| t == "the scheduled wakeup prompt") {
            break user_texts;
        }
        if std::time::Instant::now() > deadline {
            panic!(
                "scheduled wakeup did not inject its prompt within 5s; \
                     user messages so far: {user_texts:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(
        user_texts.iter().any(|t| t == "original prompt"),
        "prior conversation history must be preserved: {user_texts:?}"
    );
    // The wakeup turn finished; its cancel token must be deregistered.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while state.cancellations.lock().await.contains_key(&session_id.0) {
        assert!(
            std::time::Instant::now() < deadline,
            "wakeup turn must deregister its cancel token after finishing"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn scheduled_wakeup_turn_is_preemptible_via_cancel_token() {
    // The fix under test: a wakeup turn must register a cancel token so
    // an incoming session/prompt (or session/cancel) can abort it. The
    // provider never responds, simulating a turn stalled indefinitely
    // (e.g. an ask_user awaiting an answer that never comes); before the
    // fix, the turn guard stayed held forever and every later prompt for
    // the session queued behind it.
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
    let session = session_manager.create_session("t".to_string()).await;
    let session_id = session.id.clone();
    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
        session_manager: session_manager.clone(),
        acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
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

    let wakeup = ScheduledWakeup {
        delay_seconds: 0.01,
        reason: "test".to_string(),
        prompt: "stalling wakeup prompt".to_string(),
        recurring: false,
        interval: WakeupInterval::Delay,
        shared_prompts: None,
    };
    AcpServer::spawn_scheduled_wakeup(state.clone(), session_id.clone(), wakeup, None);

    // Wait until the wakeup turn is in flight (its token registered).
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let token = loop {
        if let Some(t) = state.cancellations.lock().await.get(&session_id.0).cloned() {
            break t;
        }
        assert!(std::time::Instant::now() < deadline, "wakeup turn must register a cancel token");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    // Preempt it, as handle_prompt_request (or handle_cancel) would.
    token.cancel();

    // The stalled turn must unwind: guard released (provable by locking
    // it ourselves) and token deregistered.
    let turn_lock = session_manager.turn_guard(&session_id).await;
    let guard = tokio::time::timeout(Duration::from_secs(5), turn_lock.lock())
        .await
        .expect("preempted wakeup turn must release the turn guard");
    drop(guard);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let entry = state.cancellations.lock().await.get(&session_id.0).cloned();
        match entry {
            // Deregistered, or already replaced by a hypothetical newer
            // turn's token (not this one) — both are correct end states.
            None => break,
            Some(t) if !t.same_token(&token) => break,
            Some(_) => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "preempted wakeup turn must deregister its own token"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
}

#[tokio::test]
async fn scheduled_wakeup_yields_to_a_pending_prompt_token() {
    // If a session/prompt has already registered its cancel token and is
    // waiting on the turn guard, a firing wakeup must NOT cancel it (the
    // prompt is fresh user engagement); the wakeup yields and drops its
    // own prompt instead.
    let responses = vec![ok_text("should never be needed")];
    let mock = MockProvider::new(responses);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));
    let session_manager = make_session_manager();
    let session = session_manager.create_session("t".to_string()).await;
    let session_id = session.id.clone();
    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
        session_manager: session_manager.clone(),
        acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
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

    // Simulate a pending session/prompt: token registered, guard free.
    let prompt_token = CancelToken::default();
    state.cancellations.lock().await.insert(session_id.0.clone(), prompt_token.clone());

    let wakeup = ScheduledWakeup {
        delay_seconds: 0.01,
        reason: "test".to_string(),
        prompt: "wakeup that must yield".to_string(),
        recurring: false,
        interval: WakeupInterval::Delay,
        shared_prompts: None,
    };
    AcpServer::spawn_scheduled_wakeup(state.clone(), session_id.clone(), wakeup, None);

    // Give the wakeup task ample time to fire and (incorrectly) act.
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(!prompt_token.is_cancelled(), "wakeup must not cancel a pending prompt's token");
    let messages = session_manager.get_messages(&session_id).await.unwrap();
    assert!(
        !messages
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.content == "wakeup that must yield")),
        "yielding wakeup must not inject its prompt"
    );
    // The pending prompt's token must still be registered, untouched.
    let entry = state.cancellations.lock().await.get(&session_id.0).cloned();
    assert!(
        entry.is_some_and(|t| t.same_token(&prompt_token)),
        "pending prompt token must remain registered"
    );
}
