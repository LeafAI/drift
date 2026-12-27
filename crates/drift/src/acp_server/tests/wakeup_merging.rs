use super::*;

#[tokio::test]
async fn schedule_wakeup_special_tool_registers_a_cancellable_background_task() {
    // The feature under test: a scheduled wakeup must show up in `/task`
    // (same registry as web_crawl) and be cancellable via
    // `/task cancel <id>` — i.e. `cancel_background_task` must find a
    // Running entry whose token stops the pending wakeup.
    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::SCHEDULE_WAKEUP_TOOL_NAME.to_string(),
        arguments: serde_json::json!({
            "delay_seconds": 3600.0,
            "reason": "poll the queue",
            "prompt": "check the queue again",
            "recurring": true
        }),
    };
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
    let session_manager = make_session_manager();
    let session = session_manager.create_session("t".to_string()).await;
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

    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;

    assert!(!result.is_error, "scheduling must succeed: {:?}", result.content);
    let task_id = result.content["task_id"]
        .as_str()
        .expect("schedule_wakeup result must report its background task id")
        .to_string();

    let tasks = session_manager.list_background_tasks(&session.id).await;
    assert_eq!(tasks.len(), 1, "the wakeup must be listed as a background task");
    assert_eq!(tasks[0].id, task_id);
    assert_eq!(tasks[0].kind, "schedule_wakeup");
    assert_eq!(tasks[0].status, drift_core::BackgroundTaskStatus::Running);

    // `/task cancel <id>` must succeed against the registered wakeup.
    session_manager.cancel_background_task(&session.id, &task_id).await.unwrap();
    assert!(session_manager.list_background_tasks(&session.id).await.is_empty());
}

/// Builds a bare `ServerState` for the wakeup-dedup tests (long delays
/// only, so nothing actually fires during the test).
async fn wakeup_dedup_state() -> (ServerState, SessionManager, DriftSessionId) {
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
    let session_manager = make_session_manager();
    let session = session_manager.create_session("t".to_string()).await;
    let sid = session.id.clone();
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
    (state, session_manager, sid)
}

fn wakeup_call(id: &str, delay: f64, prompt: &str, recurring: bool) -> drift_provider::ToolCall {
    drift_provider::ToolCall {
        id: Some(id.into()),
        name: drift_tools::SCHEDULE_WAKEUP_TOOL_NAME.to_string(),
        arguments: serde_json::json!({
            "delay_seconds": delay,
            "reason": "loop pacing",
            "prompt": prompt,
            "recurring": recurring
        }),
    }
}

#[tokio::test]
async fn recurring_wakeups_with_the_same_interval_merge_into_one_chain() {
    // The bug this guards: a model re-calling schedule_wakeup every turn
    // stacked a new infinite chain each time, multiplying wakeups.
    let (state, session_manager, sid) = wakeup_dedup_state().await;

    let first = AcpServer::execute_special_tool(
        &state,
        &sid,
        &None,
        &None,
        None,
        None,
        &wakeup_call("c1", 900.0, "check the queue", true),
    )
    .await;
    assert!(!first.is_error);
    let task_id = first.content["task_id"].as_str().unwrap().to_string();
    assert!(first.content["merged_into_existing"].is_null(), "first call is not a merge");

    // Same interval, different prompt -> merges, no new task.
    let second = AcpServer::execute_special_tool(
        &state,
        &sid,
        &None,
        &None,
        None,
        None,
        &wakeup_call("c2", 900.0, "also check CI", true),
    )
    .await;
    assert!(!second.is_error);
    assert_eq!(second.content["merged_into_existing"], true);
    assert_eq!(second.content["task_id"], task_id, "merged into the same chain");
    assert_eq!(second.content["merged_prompt_count"], 2);

    let tasks = session_manager.list_background_tasks(&sid).await;
    assert_eq!(tasks.len(), 1, "only one chain must exist: {tasks:?}");

    // The union is what the chain will inject next.
    let active = state.active_wakeups.lock().await;
    let chain = &active.get(&sid.0).unwrap()[0];
    let prompts = chain.prompts.read().unwrap().clone();
    assert_eq!(prompts, vec!["check the queue".to_string(), "also check CI".to_string()]);
}

#[tokio::test]
async fn merging_an_identical_prompt_does_not_duplicate_it() {
    let (state, _sm, sid) = wakeup_dedup_state().await;
    for id in ["c1", "c2", "c3"] {
        let r = AcpServer::execute_special_tool(
            &state,
            &sid,
            &None,
            &None,
            None,
            None,
            &wakeup_call(id, 900.0, "same prompt every turn", true),
        )
        .await;
        assert!(!r.is_error);
    }
    let active = state.active_wakeups.lock().await;
    let chain = &active.get(&sid.0).unwrap()[0];
    assert_eq!(
        chain.prompts.read().unwrap().len(),
        1,
        "an identical prompt must not be appended again"
    );
}

#[tokio::test]
async fn different_intervals_and_one_shot_wakeups_are_not_merged() {
    let (state, session_manager, sid) = wakeup_dedup_state().await;
    // Recurring, 900s.
    let a = AcpServer::execute_special_tool(
        &state,
        &sid,
        &None,
        &None,
        None,
        None,
        &wakeup_call("c1", 900.0, "p1", true),
    )
    .await;
    // Recurring, different interval -> its own chain.
    let b = AcpServer::execute_special_tool(
        &state,
        &sid,
        &None,
        &None,
        None,
        None,
        &wakeup_call("c2", 1800.0, "p2", true),
    )
    .await;
    // One-shot at the same interval as `a` -> never merged (a one-shot
    // is a distinct, finite intent).
    let c = AcpServer::execute_special_tool(
        &state,
        &sid,
        &None,
        &None,
        None,
        None,
        &wakeup_call("c3", 900.0, "p3", false),
    )
    .await;

    for r in [&a, &b, &c] {
        assert!(!r.is_error);
        assert!(r.content["merged_into_existing"].is_null(), "no merge expected: {r:?}");
    }
    assert_eq!(
        session_manager.list_background_tasks(&sid).await.len(),
        3,
        "three independent tasks"
    );
    let active = state.active_wakeups.lock().await;
    assert_eq!(
        active.get(&sid.0).unwrap().len(),
        2,
        "only the two recurring chains are tracked for dedup"
    );
}

#[tokio::test]
async fn a_cancelled_chain_is_not_merged_into() {
    let (state, session_manager, sid) = wakeup_dedup_state().await;
    let first = AcpServer::execute_special_tool(
        &state,
        &sid,
        &None,
        &None,
        None,
        None,
        &wakeup_call("c1", 900.0, "p1", true),
    )
    .await;
    let first_task = first.content["task_id"].as_str().unwrap().to_string();
    session_manager.cancel_background_task(&sid, &first_task).await.unwrap();

    // A new recurring call at the same interval must start a fresh chain
    // rather than merging into the dead one.
    let second = AcpServer::execute_special_tool(
        &state,
        &sid,
        &None,
        &None,
        None,
        None,
        &wakeup_call("c2", 900.0, "p2", true),
    )
    .await;
    assert!(
        second.content["merged_into_existing"].is_null(),
        "must not merge into a cancelled chain"
    );
    assert_ne!(second.content["task_id"].as_str().unwrap(), first_task);
}

#[test]
fn same_wakeup_interval_tolerates_sub_second_drift() {
    assert!(same_wakeup_interval(900.0, 900.0));
    assert!(same_wakeup_interval(900.0, 900.4), "sub-second drift is the same interval");
    assert!(!same_wakeup_interval(900.0, 901.5));
    assert!(!same_wakeup_interval(900.0, 1800.0));
}

#[test]
fn effective_prompt_joins_merged_prompts_and_falls_back_to_the_single_one() {
    let base = ScheduledWakeup {
        delay_seconds: 900.0,
        reason: "r".into(),
        prompt: "only".into(),
        recurring: true,
        interval: WakeupInterval::Delay,
        shared_prompts: None,
    };
    assert_eq!(base.effective_prompt(), "only", "no shared cell -> the single prompt");

    let merged = ScheduledWakeup {
        shared_prompts: Some(Arc::new(std::sync::RwLock::new(vec![
            "first".to_string(),
            "second".to_string(),
        ]))),
        ..base.clone()
    };
    assert_eq!(merged.effective_prompt(), "first\n\nsecond");

    let empty = ScheduledWakeup {
        shared_prompts: Some(Arc::new(std::sync::RwLock::new(Vec::new()))),
        ..base
    };
    assert_eq!(empty.effective_prompt(), "only", "empty cell falls back to the original");
}

#[tokio::test]
async fn cancelled_wakeup_during_sleep_never_fires() {
    // Tripping the registration's cancel token while the wakeup is still
    // sleeping must drop it entirely: no prompt injection, no turn — and
    // for a recurring wakeup, no rescheduling either (the whole chain is
    // dead, which is the point of `/task cancel`).
    let responses = vec![ok_text("should never run")];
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

    let (task_id, cancel_token, progress) = session_manager
        .register_background_task(&session_id, "schedule_wakeup", "test wakeup".to_string())
        .await;
    let wakeup = ScheduledWakeup {
        delay_seconds: 0.05,
        reason: "test".to_string(),
        prompt: "cancelled wakeup prompt".to_string(),
        recurring: true,
        interval: WakeupInterval::Delay,
        shared_prompts: None,
    };
    AcpServer::spawn_scheduled_wakeup(
        state.clone(),
        session_id.clone(),
        wakeup,
        Some(WakeupTaskRegistration {
            task_id: task_id.clone(),
            cancel_token: cancel_token.clone(),
            progress: progress.clone(),
        }),
    );

    // Cancel before the first fire, then wait well past several
    // recurrence intervals: if cancellation were ignored, a recurring
    // 50ms chain would inject its prompt many times in 300ms.
    cancel_token.cancel();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let messages = session_manager.get_messages(&session_id).await.unwrap();
    assert!(
        !messages
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.content == "cancelled wakeup prompt")),
        "a wakeup cancelled while sleeping must never inject its prompt"
    );
}

#[tokio::test]
async fn registered_wakeup_records_terminal_status_when_it_fires() {
    // A non-recurring registered wakeup that fires and runs its turn to
    // completion must record a terminal status on its /task entry (here
    // Failed: the test has no live ACP connection, so the result cannot
    // be delivered — the important part is that the entry leaves the
    // Running state instead of leaking forever).
    let responses = vec![ok_text("woke up")];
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

    let (task_id, cancel_token, progress) = session_manager
        .register_background_task(&session_id, "schedule_wakeup", "test wakeup".to_string())
        .await;
    let wakeup = ScheduledWakeup {
        delay_seconds: 0.01,
        reason: "test".to_string(),
        prompt: "one-shot wakeup prompt".to_string(),
        recurring: false,
        interval: WakeupInterval::Delay,
        shared_prompts: None,
    };
    AcpServer::spawn_scheduled_wakeup(
        state.clone(),
        session_id.clone(),
        wakeup,
        Some(WakeupTaskRegistration { task_id: task_id.clone(), cancel_token, progress }),
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let tasks = session_manager.list_background_tasks(&session_id).await;
        let finished = tasks.iter().any(|t| t.status != drift_core::BackgroundTaskStatus::Running);
        if finished {
            let task = tasks.iter().find(|t| t.id == task_id).unwrap();
            assert_eq!(task.status, drift_core::BackgroundTaskStatus::Failed);
            assert!(
                task.result_summary.as_deref().unwrap_or("").contains("disconnected"),
                "summary must explain the dropped delivery: {:?}",
                task.result_summary
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "fired one-shot wakeup must record a terminal background-task status"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
