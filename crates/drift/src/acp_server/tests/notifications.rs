use super::*;

#[tokio::test]
async fn loop_emits_tool_call_and_update_notifications() {
    use drift_provider::{GenerateResponse, ToolCall, ToolResult};

    // `first` carries a pre-captured tool result so the loop forwards it
    // without touching the registry, then calls the provider again to get
    // `final_resp`.
    let first = GenerateResponse {
        provider_replay: None,
        text: String::new(),
        tool_calls: vec![ToolCall {
            name: "file_read".into(),
            arguments: json!({ "path": "/tmp/x" }),
            id: Some("call-1".into()),
        }],
        tool_results: vec![ToolResult {
            name: "file_read".into(),
            content: json!("file contents"),
            is_error: false,
            id: Some("call-1".into()),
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
    let session_id = DriftSessionId("toolcall-notif-test".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;
    state.session_manager.add_message(&session_id, Message::User("read it".into())).await.unwrap();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionNotification>();
    let out =
        AcpServer::run_tool_calling_loop(state.clone(), &session_id, None, Some(tx), None, None)
            .await
            .unwrap();
    assert_eq!(out, "done");

    let mut started: Option<AcpToolCall> = None;
    let mut completed: Option<ToolCallUpdate> = None;
    while let Ok(n) = rx.try_recv() {
        match n.update {
            SessionUpdate::ToolCall(tc) => started = Some(tc),
            SessionUpdate::ToolCallUpdate(u) => completed = Some(u),
            _ => {}
        }
    }

    let started = started.expect("a tool_call notification must be emitted");
    assert_eq!(started.tool_call_id.0.as_ref(), "call-1");
    assert_eq!(started.status, ToolCallStatus::InProgress);
    assert_eq!(started.kind, AcpToolKind::Read);
    assert_eq!(started.raw_input, Some(json!({ "path": "/tmp/x" })));
    let started_meta = started.meta.expect("tool_call meta must be attached");
    assert_eq!(started_meta["toolName"], "file_read");

    let completed = completed.expect("a tool_call_update notification must be emitted");
    assert_eq!(completed.tool_call_id.0.as_ref(), "call-1");
    assert_eq!(completed.fields.status, Some(ToolCallStatus::Completed));
    assert_eq!(completed.fields.raw_output, Some(json!("file contents")));
    let completed_meta = completed.meta.expect("tool_call_update meta must be attached");
    assert_eq!(completed_meta["toolName"], "file_read");
}

#[tokio::test]
async fn usage_update_reports_context_window_as_size() {
    use drift_provider::TokenUsage;

    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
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
        context_window: 128_000,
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
    let session_id = DriftSessionId("usage-size-test".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;

    let usage = TokenUsage {
        input_tokens: 100,
        output_tokens: 20,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
    };

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionNotification>();
    AcpServer::send_usage_update(&state, &session_id, &usage, None, &Some(tx)).await;

    let notification = rx.try_recv().expect("a usage update must be emitted");
    match notification.update {
        SessionUpdate::UsageUpdate(u) => {
            assert_eq!(u.size, 128_000, "size must equal the configured context window");
            assert_eq!(
                u.used,
                usage.context_total(),
                "used must equal context total (input + cache_read)"
            );
            let meta = u.meta.expect("meta must be attached");
            assert_eq!(meta["sizeHuman"], "128K", "sizeHuman is the formatted window");
            assert_eq!(
                meta["usedHuman"], "120",
                "usedHuman = input(100) + cache_read(0) + output(20)"
            );
            assert_eq!(meta["inputHuman"], "100", "inputHuman is the formatted input");
            assert_eq!(meta["outputHuman"], "20", "outputHuman is the formatted output");
            assert_eq!(meta["turnTotalHuman"], "20", "turnTotalHuman matches the total");
        }
        other => panic!("expected a UsageUpdate, got {other:?}"),
    }
}

#[test]
fn format_token_count_scales_to_k_and_m() {
    assert_eq!(format_token_count(0), "0");
    assert_eq!(format_token_count(512), "512");
    assert_eq!(format_token_count(999), "999");
    assert_eq!(format_token_count(1_000), "1K");
    assert_eq!(format_token_count(1_200), "1.2K");
    assert_eq!(format_token_count(128_000), "128K");
    assert_eq!(format_token_count(999_999), "999.9K");
    assert_eq!(format_token_count(1_000_000), "1M");
    assert_eq!(format_token_count(1_500_000), "1.5M");
    assert_eq!(format_token_count(12_340_000), "12.3M");
}

#[tokio::test]
async fn usage_update_size_is_zero_when_context_window_unset() {
    use drift_provider::TokenUsage;

    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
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
    let session_id = DriftSessionId("usage-size-unset-test".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;

    let usage = TokenUsage {
        input_tokens: 10,
        output_tokens: 2,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
    };

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionNotification>();
    AcpServer::send_usage_update(&state, &session_id, &usage, None, &Some(tx)).await;

    let notification = rx.try_recv().expect("a usage update must be emitted");
    match notification.update {
        SessionUpdate::UsageUpdate(u) => {
            assert_eq!(u.size, 0, "size stays 0 when context window is unknown");
        }
        other => panic!("expected a UsageUpdate, got {other:?}"),
    }
}

fn small_change() -> drift_tools::ChangeReport {
    drift_tools::ChangeReport::Text {
        path: "/p/f.txt".into(),
        old: Some("a".into()),
        new: "abc".into(),
    }
}

#[test]
fn a_completed_call_with_a_change_puts_the_diff_first_then_the_text() {
    let u = completed_tool_call_update(&tool_result("file_write", false), Some(&small_change()));
    let content = u.fields.content.expect("content");
    assert_eq!(content.len(), 2);
    assert!(matches!(content[0], ToolCallContent::Diff(_)));
    assert!(matches!(content[1], ToolCallContent::Content(_)));
}

#[test]
fn a_failed_call_never_carries_a_diff_even_if_a_change_was_found() {
    // Nothing was changed by a failed call, so a diff on it would be a lie.
    let u = completed_tool_call_update(&tool_result("file_write", true), Some(&small_change()));
    let content = u.fields.content.expect("content");
    assert_eq!(content.len(), 1);
    assert!(matches!(content[0], ToolCallContent::Content(_)));
    assert!(u.meta.as_ref().is_none_or(|m| !m.contains_key("diff")));
}

#[test]
fn a_failed_call_carries_no_size_note_either() {
    let big = drift_tools::ChangeReport::TooLarge {
        path: "/p/big".into(),
        old_bytes: None,
        new_bytes: 9_999_999,
    };
    let u = completed_tool_call_update(&tool_result("file_write", true), Some(&big));
    assert!(u.meta.as_ref().is_none_or(|m| !m.contains_key("diff")));
}

#[test]
fn without_a_change_the_update_is_exactly_what_it_always_was() {
    let u = completed_tool_call_update(&tool_result("file_read", false), None);
    let content = u.fields.content.expect("content");
    assert_eq!(content.len(), 1);
    let meta = u.meta.expect("meta");
    assert_eq!(meta.len(), 1, "only the existing toolName entry: {meta:?}");
    assert_eq!(meta["toolName"], "file_read");
}

#[test]
fn an_oversized_change_adds_a_size_note_to_meta_and_keeps_toolname() {
    let big = drift_tools::ChangeReport::TooLarge {
        path: "/p/big".into(),
        old_bytes: Some(10),
        new_bytes: 300_000,
    };
    let u = completed_tool_call_update(&tool_result("file_write", false), Some(&big));
    assert_eq!(u.fields.content.expect("content").len(), 1, "no diff block");
    let meta = u.meta.expect("meta");
    assert_eq!(meta["toolName"], "file_write");
    assert_eq!(meta["diff"]["truncated"], true);
    assert_eq!(meta["diff"]["newBytes"], 300_000);
}

#[test]
fn the_models_raw_output_is_never_touched_by_a_change() {
    let r = tool_result("file_write", false);
    let with = completed_tool_call_update(&r, Some(&small_change()));
    let without = completed_tool_call_update(&r, None);
    assert_eq!(with.fields.raw_output, without.fields.raw_output);
    assert_eq!(with.fields.raw_output, Some(r.content.clone()));
}
