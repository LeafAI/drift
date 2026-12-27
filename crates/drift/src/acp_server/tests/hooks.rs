use super::*;

#[tokio::test]
async fn pre_tool_use_deny_blocks_execution_without_running_the_tool() {
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let registry = Arc::new(registry);
    let calls = vec![drift_provider::ToolCall {
        name: "mock_tool".to_string(),
        arguments: json!({ "test": "value" }),
        id: Some("c1".to_string()),
    }];
    // exit 2 -> blocking deny; stderr becomes the reason surfaced to the model.
    let hooks = hooks_config_for(
        "PreToolUse",
        Some("mock_tool"),
        "cat >/dev/null; echo 'no mock tools allowed' 1>&2; exit 2",
    );

    let results = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &calls,
        None,
        false,
        None,
        SessionContext::test(),
        Some(&hooks),
        Duration::from_secs(1),
        None,
    )
    .await;

    assert_eq!(results.len(), 1);
    assert!(results[0].is_error);
    let msg = results[0].content.to_string();
    assert!(msg.contains("no mock tools allowed"), "got: {msg}");
    assert!(msg.contains("blocked by a pre-tool-use hook"), "got: {msg}");
}

#[tokio::test]
async fn pre_tool_use_non_matching_matcher_does_not_block() {
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let registry = Arc::new(registry);
    let calls = vec![drift_provider::ToolCall {
        name: "mock_tool".to_string(),
        arguments: json!({ "test": "value" }),
        id: Some("c1".to_string()),
    }];
    // Matcher only fires for a different tool name -> mock_tool runs normally.
    let hooks = hooks_config_for("PreToolUse", Some("other_tool"), "cat >/dev/null; exit 2");

    let results = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &calls,
        None,
        false,
        None,
        SessionContext::test(),
        Some(&hooks),
        Duration::from_secs(1),
        None,
    )
    .await;

    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error);
    assert_eq!(results[0].content, json!({ "result": "success", "input": { "test": "value" } }));
}

#[tokio::test]
async fn pre_tool_use_updated_input_replaces_arguments_before_execution() {
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let registry = Arc::new(registry);
    let calls = vec![drift_provider::ToolCall {
        name: "mock_tool".to_string(),
        arguments: json!({ "test": "original" }),
        id: Some("c1".to_string()),
    }];
    let hooks = hooks_config_for(
        "PreToolUse",
        Some("mock_tool"),
        r#"cat >/dev/null; echo '{"updated_input": {"test": "patched"}}'"#,
    );

    let results = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &calls,
        None,
        false,
        None,
        SessionContext::test(),
        Some(&hooks),
        Duration::from_secs(1),
        None,
    )
    .await;

    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error);
    assert_eq!(
        results[0].content,
        json!({ "result": "success", "input": { "test": "patched" } }),
        "MockTool must have executed against the hook's updated_input, not the original"
    );
}

#[tokio::test]
async fn post_tool_use_additional_context_is_appended_to_result_content() {
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let registry = Arc::new(registry);
    let calls = vec![drift_provider::ToolCall {
        name: "mock_tool".to_string(),
        arguments: json!({ "test": "value" }),
        id: Some("c1".to_string()),
    }];
    let hooks = hooks_config_for(
        "PostToolUse",
        Some("mock_tool"),
        r#"cat >/dev/null; echo '{"additional_context": "remember to double-check X"}'"#,
    );

    let results = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &calls,
        None,
        false,
        None,
        SessionContext::test(),
        Some(&hooks),
        Duration::from_secs(1),
        None,
    )
    .await;

    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error);
    let obj = results[0].content.as_object().expect("object content with hook_context");
    assert_eq!(
        obj.get("result").unwrap(),
        &json!({ "result": "success", "input": { "test": "value" } })
    );
    assert_eq!(obj.get("hook_context").unwrap(), "remember to double-check X");
}

#[tokio::test]
async fn post_tool_use_hook_does_not_run_for_a_denied_call() {
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let registry = Arc::new(registry);
    let calls = vec![drift_provider::ToolCall {
        name: "mock_tool".to_string(),
        arguments: json!({ "test": "value" }),
        id: Some("c1".to_string()),
    }];
    let mut hooks_map = HashMap::new();
    hooks_map.insert(
        "PreToolUse".to_string(),
        vec![drift_tools::hooks_config::MatcherGroup {
            matcher: Some("mock_tool".to_string()),
            hooks: vec![drift_tools::hooks_config::HookHandler {
                command: "cat >/dev/null; exit 2".to_string(),
                timeout: None,
            }],
        }],
    );
    hooks_map.insert(
        "PostToolUse".to_string(),
        vec![drift_tools::hooks_config::MatcherGroup {
            matcher: Some("mock_tool".to_string()),
            hooks: vec![drift_tools::hooks_config::HookHandler {
                command: r#"cat >/dev/null; echo '{"additional_context": "should never appear"}'"#
                    .to_string(),
                timeout: None,
            }],
        }],
    );
    let hooks = drift_tools::hooks_config::HooksConfig { hooks: hooks_map };

    let results = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &calls,
        None,
        false,
        None,
        SessionContext::test(),
        Some(&hooks),
        Duration::from_secs(1),
        None,
    )
    .await;

    assert_eq!(results.len(), 1);
    assert!(results[0].is_error, "PreToolUse deny must still block execution");
    let msg = results[0].content.to_string();
    assert!(
        !msg.contains("should never appear"),
        "PostToolUse hook must not run for a call PreToolUse already denied: {msg}"
    );
}

// ========================================================================
// Lifecycle hook tests (SessionStart/SessionEnd/UserPromptSubmit/Stop,
// PreCompact/PostCompact)
// ========================================================================

#[tokio::test]
async fn user_prompt_submit_hook_deny_blocks_the_prompt() {
    // exit 2 -> blocking deny; stderr is the reason.
    let hooks = hooks_config_for(
        "UserPromptSubmit",
        None,
        "cat >/dev/null; echo 'not allowed here' >&2; exit 2",
    );
    let sid = DriftSessionId("upsh-deny".to_string());
    let cwd = std::env::current_dir().unwrap();
    let result = run_user_prompt_submit_hook(&hooks, &sid, &cwd, "do something").await;
    let reason = result.expect_err("deny must block the prompt");
    assert!(reason.contains("not allowed here"), "hook's reason surfaces: {reason}");
}

#[tokio::test]
async fn user_prompt_submit_hook_appends_additional_context() {
    let hooks = hooks_config_for(
        "UserPromptSubmit",
        None,
        r#"cat >/dev/null; echo '{"additional_context": "on branch main"}'"#,
    );
    let sid = DriftSessionId("upsh-ctx".to_string());
    let cwd = std::env::current_dir().unwrap();
    let result = run_user_prompt_submit_hook(&hooks, &sid, &cwd, "do something").await.unwrap();
    assert!(result.starts_with("do something"), "original prompt kept: {result}");
    assert!(result.contains("on branch main"), "hook context appended: {result}");
}

#[tokio::test]
async fn user_prompt_submit_hook_passthrough_when_unconfigured() {
    let hooks = drift_tools::hooks_config::HooksConfig::default();
    let sid = DriftSessionId("upsh-pass".to_string());
    let cwd = std::env::current_dir().unwrap();
    let result = run_user_prompt_submit_hook(&hooks, &sid, &cwd, "hello").await.unwrap();
    assert_eq!(result, "hello", "no hooks -> prompt unchanged");
}

#[tokio::test]
async fn stop_hook_deny_reason_continues_the_turn() {
    let hooks =
        hooks_config_for("Stop", None, "cat >/dev/null; echo 'plan item 3 still open' >&2; exit 2");
    let sid = DriftSessionId("stop-continue".to_string());
    let reason = run_stop_hook(&hooks, &sid).await;
    assert_eq!(reason.as_deref(), Some("plan item 3 still open"));
}

#[tokio::test]
async fn stop_hook_none_lets_the_turn_end() {
    let hooks = hooks_config_for("Stop", None, "cat >/dev/null; exit 0");
    let sid = DriftSessionId("stop-end".to_string());
    assert_eq!(run_stop_hook(&hooks, &sid).await, None);
    // Unconfigured behaves the same.
    let empty = drift_tools::hooks_config::HooksConfig::default();
    assert_eq!(run_stop_hook(&empty, &sid).await, None);
}

#[tokio::test]
async fn session_start_and_end_hooks_receive_the_lifecycle_payload() {
    // Both hooks write their stdin (the event payload) to a file; assert
    // the common fields and the per-event extras arrive as documented.
    let dir = tempfile::tempdir().unwrap();
    let start_out = dir.path().join("start.json");
    let end_out = dir.path().join("end.json");
    let start_hooks =
        hooks_config_for("SessionStart", None, &format!("cat > {}", start_out.display()));
    let end_hooks = hooks_config_for("SessionEnd", None, &format!("cat > {}", end_out.display()));
    let sid = DriftSessionId("lifecycle-payload".to_string());

    run_session_start_hook(&start_hooks, &sid, "new").await;
    let start_payload: Value =
        serde_json::from_str(&std::fs::read_to_string(&start_out).unwrap()).unwrap();
    assert_eq!(start_payload["hook_event_name"], "SessionStart");
    assert_eq!(start_payload["session_id"], "lifecycle-payload");
    assert_eq!(start_payload["source"], "new");
    assert!(start_payload["cwd"].is_string());

    run_session_end_hook(&end_hooks, &sid, "close").await;
    let end_payload: Value =
        serde_json::from_str(&std::fs::read_to_string(&end_out).unwrap()).unwrap();
    assert_eq!(end_payload["hook_event_name"], "SessionEnd");
    assert_eq!(end_payload["reason"], "close");
}

#[tokio::test]
async fn pre_and_post_compact_hooks_fire_around_compaction() {
    // A provider whose only reply is the summary text used by compact_once.
    let provider = MockProvider::new(vec![text_only_response("summary of earlier messages")]);
    let session_manager = SessionManager::new();
    let session = session_manager.create_session("t".to_string()).await;
    let sid = session.id.clone();
    for i in 0..6 {
        session_manager
            .add_message(&sid, Message::User(format!("message {i}").into()))
            .await
            .unwrap();
        session_manager
            .add_message(&sid, Message::Assistant(format!("reply {i}").into()))
            .await
            .unwrap();
    }

    let dir = tempfile::tempdir().unwrap();
    let pre_out = dir.path().join("pre.json");
    let post_out = dir.path().join("post.json");
    let mut hooks_map = HashMap::new();
    hooks_map.insert(
        "PreCompact".to_string(),
        vec![drift_tools::hooks_config::MatcherGroup {
            matcher: None,
            hooks: vec![drift_tools::hooks_config::HookHandler {
                command: format!("cat > {}", pre_out.display()),
                timeout: None,
            }],
        }],
    );
    hooks_map.insert(
        "PostCompact".to_string(),
        vec![drift_tools::hooks_config::MatcherGroup {
            matcher: None,
            hooks: vec![drift_tools::hooks_config::HookHandler {
                command: format!("cat > {}", post_out.display()),
                timeout: None,
            }],
        }],
    );

    let state = ServerState {
        provider_config: None,
        provider: Arc::new(Mutex::new(provider)) as Arc<Mutex<dyn TextGenerator>>,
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
        hooks: drift_tools::hooks_config::HooksConfig { hooks: hooks_map },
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

    let summarized = AcpServer::compact_once(&state, &sid, 2, &None).await.unwrap();
    assert!(summarized > 0, "compaction must actually summarize");

    let pre: Value = serde_json::from_str(&std::fs::read_to_string(&pre_out).unwrap()).unwrap();
    assert_eq!(pre["hook_event_name"], "PreCompact");
    assert_eq!(pre["summarize_count"].as_u64().unwrap() as usize, summarized);
    assert!(pre["message_count"].as_u64().unwrap() >= 12);

    let post: Value = serde_json::from_str(&std::fs::read_to_string(&post_out).unwrap()).unwrap();
    assert_eq!(post["hook_event_name"], "PostCompact");
    assert_eq!(post["summarized_count"].as_u64().unwrap() as usize, summarized);
    assert!(
        post["message_count"].as_u64().unwrap() < 12 + 1,
        "post-compaction count reflects the shrunk history: {post}"
    );
}
