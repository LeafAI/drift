use super::*;

// ========================================================================
// ask_user special-tool tests
// ========================================================================

/// A [`drift_tools::UserPrompter`] that always answers with a fixed
/// [`drift_tools::UserAnswer`], for exercising `ask_user`'s result
/// shape without a live ACP/terminal round-trip.
struct FixedUserPrompter(drift_tools::UserAnswer);

#[async_trait]
impl drift_tools::UserPrompter for FixedUserPrompter {
    async fn ask_question(
        &self,
        _question: &str,
        _options: &[String],
    ) -> Option<drift_tools::UserAnswer> {
        Some(self.0.clone())
    }
}

#[tokio::test]
async fn ask_user_special_tool_includes_extra_free_text_when_present() {
    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::ASK_USER_TOOL_NAME.to_string(),
        arguments: serde_json::json!({
            "question": "Which model?",
            "options": ["Fast", "Accurate"]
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

    let user_prompter: Option<Arc<dyn drift_tools::UserPrompter>> =
        Some(Arc::new(FixedUserPrompter(drift_tools::UserAnswer {
            label: "Accurate".to_string(),
            extra: Some("but keep it under 500ms".to_string()),
        })));

    let result = AcpServer::execute_special_tool(
        &state,
        &session.id,
        &user_prompter,
        &None,
        None,
        None,
        &tc,
    )
    .await;

    assert!(!result.is_error, "ask_user must succeed: {:?}", result.content);
    assert_eq!(result.content["answer"], "Accurate");
    assert_eq!(result.content["extra"], "but keep it under 500ms");
}

#[tokio::test]
async fn ask_user_special_tool_extra_is_null_when_absent() {
    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::ASK_USER_TOOL_NAME.to_string(),
        arguments: serde_json::json!({
            "question": "Which model?",
            "options": ["Fast", "Accurate"]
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

    let user_prompter: Option<Arc<dyn drift_tools::UserPrompter>> =
        Some(Arc::new(FixedUserPrompter(drift_tools::UserAnswer {
            label: "Fast".to_string(),
            extra: None,
        })));

    let result = AcpServer::execute_special_tool(
        &state,
        &session.id,
        &user_prompter,
        &None,
        None,
        None,
        &tc,
    )
    .await;

    assert!(!result.is_error, "ask_user must succeed: {:?}", result.content);
    assert_eq!(result.content["answer"], "Fast");
    assert!(result.content["extra"].is_null());
}

#[tokio::test]
async fn local_prompt_tool_acknowledges_queue_and_sync_result_and_checks_owner() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, source) = make_state_with_persisted_session(dir.path()).await;
    let target = state.session_manager.create_session("Target".into()).await;
    let foreign = state.session_manager.create_session("Foreign".into()).await;
    assert_ne!(source.id, target.id);
    let alice = ConnectionEpoch::new(ConnectionMeta::new(Some("alice".into())));
    let bob = ConnectionEpoch::new(ConnectionMeta::new(Some("bob".into())));
    state.connections.claim(&source.id.0, &alice);
    state.connections.claim(&target.id.0, &alice);
    state.connections.claim(&foreign.id.0, &bob);
    state.provider = Arc::new(Mutex::new(MockProvider::new(vec![
        GenerateResponse {
            text: "LOCAL_NOTIFY_REPLY".into(),
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "LOCAL_SYNC_REPLY".into(),
            is_finished: true,
            ..Default::default()
        },
    ])));
    let list = ToolCall {
        id: Some("list".into()),
        name: "session_list".into(),
        arguments: serde_json::json!({}),
    };
    let list =
        AcpServer::execute_special_tool(&state, &source.id, &None, &None, None, None, &list).await;
    assert!(!list.is_error);
    assert_eq!(list.content["sessions"].as_array().unwrap().len(), 2);
    assert!(!list.content.to_string().contains(&foreign.id.0));
    let call = |id: &str, text: &str, mode: &str| ToolCall {
        id: Some("message".into()),
        name: "prompt".into(),
        arguments: serde_json::json!({"session_id":id,"prompt":text,"mode":mode}),
    };
    let refused = AcpServer::execute_special_tool(
        &state,
        &source.id,
        &None,
        &None,
        None,
        None,
        &call(&foreign.id.0, "forbidden", "notify"),
    )
    .await;
    assert!(refused.is_error);
    let self_call = AcpServer::execute_special_tool(
        &state,
        &source.id,
        &None,
        &None,
        None,
        None,
        &call(&source.id.0, "self", "sync"),
    )
    .await;
    assert!(self_call.is_error);
    let lock = state.session_manager.turn_guard(&target.id).await;
    let guard = lock.lock().await;
    let accepted = tokio::time::timeout(
        Duration::from_secs(1),
        AcpServer::execute_special_tool(
            &state,
            &source.id,
            &None,
            &None,
            None,
            None,
            &call(&target.id.0, "test notification", "notify"),
        ),
    )
    .await
    .unwrap();
    assert!(!accepted.is_error, "{:?}", accepted.content);
    assert_eq!(accepted.content["status"], "accepted");
    assert_eq!(state.connections.prompts.len(&target.id.0), 1);
    assert!(
        !format!("{:?}", state.session_manager.get_session(&target.id).await.unwrap().messages)
            .contains("test notification")
    );
    drop(guard);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let data = state.session_manager.get_session(&target.id).await.unwrap();
            if format!("{:?}", data.messages).contains("LOCAL_NOTIFY_REPLY") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        AcpServer::execute_special_tool(
            &state,
            &source.id,
            &None,
            &None,
            None,
            None,
            &call(&target.id.0, "test synchronous", "sync"),
        ),
    )
    .await
    .unwrap();
    assert!(!result.is_error, "{:?}", result.content);
    assert_eq!(result.content["text"], "LOCAL_SYNC_REPLY");
    assert_eq!(result.content["status"], "completed");
    // The depth is kept by session id for the whole process, and a test that starts in the same
    // second has a session of the same id: this one needs an id that no other test has.
    let sender = DriftSessionId("sender-started-by-a-peer".into());
    state
        .session_manager
        .create_delegation_session(&source.id, &sender.0, "Sender".to_string())
        .await;
    state.connections.claim(&sender.0, &alice);
    let _depth = crate::agent_conn::BrotherDepthGuard::enter(&sender.0, 1);
    let blocked = AcpServer::execute_special_tool(
        &state,
        &sender,
        &None,
        &None,
        None,
        None,
        &call(&target.id.0, "private target", "notify"),
    )
    .await;
    assert!(blocked.is_error);
}

#[tokio::test]
async fn an_async_prompt_brings_the_reply_back_and_can_be_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, source) = make_state_with_persisted_session(dir.path()).await;
    let target = state.session_manager.create_session("Target".into()).await;
    let alice = ConnectionEpoch::new(ConnectionMeta::new(Some("alice".into())));
    state.connections.claim(&source.id.0, &alice);
    state.connections.claim(&target.id.0, &alice);
    // The target's reply, then whatever the woken sender says.
    let reply = |text: &str| GenerateResponse {
        text: text.into(),
        is_finished: true,
        ..Default::default()
    };
    state.provider = Arc::new(Mutex::new(MockProvider::new(vec![
        GenerateResponse {
            text: "FIRST_I_LOOK".into(),
            tool_calls: vec![ToolCall {
                id: Some("look".into()),
                name: "session_list".into(),
                arguments: serde_json::json!({}),
            }],
            ..Default::default()
        },
        reply("REMOTE_REPORT"),
        reply("SENDER_WOKE"),
    ])));
    let call = |name: &str, arguments: serde_json::Value| ToolCall {
        id: Some("call".into()),
        name: name.into(),
        arguments,
    };
    let ask = serde_json::json!({"session_id":target.id.0,"prompt":"how is it going"});
    let send = call("prompt", ask.clone());
    let lock = state.session_manager.turn_guard(&target.id).await;
    let guard = lock.lock().await;
    let run = |tc: ToolCall| {
        let (state, id) = (state.clone(), source.id.clone());
        async move {
            let run = AcpServer::execute_special_tool(&state, &id, &None, &None, None, None, &tc);
            tokio::time::timeout(Duration::from_secs(2), run).await.unwrap()
        }
    };
    // The target is busy, and the sender is not held up by that.
    let accepted = run(send.clone()).await;
    assert!(!accepted.is_error, "{:?}", accepted.content);
    assert_eq!(accepted.content["status"], "accepted");
    let task = accepted.content["task_id"].as_str().unwrap().to_string();
    let tasks = state.session_manager.list_background_tasks(&source.id).await;
    assert!(tasks.iter().any(|t| t.id == task && t.description.contains(&target.id.0)));
    drop(guard);
    let seen = |what: &'static str| {
        let (state, id) = (state.clone(), source.id.clone());
        async move {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let data = state.session_manager.get_session(&id).await.unwrap();
                    if format!("{:?}", data.messages).contains(what) {
                        break format!("{:?}", data.messages);
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap()
        }
    };
    let said = seen("SENDER_WOKE").await;
    assert!(said.contains("not by the user"), "{said}");
    // All that the target said, once, and not only how it ended.
    assert!(said.contains("FIRST_I_LOOK\\n\\nREMOTE_REPORT"), "{said}");

    // Stopped waiting: the other session still gets the prompt, and nothing comes back.
    let guard = lock.lock().await;
    let second = run(send).await;
    assert!(!second.is_error, "{:?}", second.content);
    let task = second.content["task_id"].as_str().expect(&second.content.to_string()).to_string();
    let stopped = run(call("task_stop", serde_json::json!({"task_id":task}))).await;
    assert!(!stopped.is_error, "{:?}", stopped.content);
    drop(guard);
    tokio::time::timeout(Duration::from_secs(10), async {
        while state.connections.prompts.len(&target.id.0) > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let data = state.session_manager.get_session(&source.id).await.unwrap();
    assert!(!format!("{:?}", data.messages).contains(&format!("[background task {task}]")));
}
