use super::*;

// ========================================================================
// web_crawl special-tool tests
// ========================================================================

#[tokio::test]
async fn web_crawl_special_tool_returns_immediately_with_task_id_without_blocking() {
    // The whole point of making web_crawl a special tool: the call must
    // return right away with a task id (the crawl itself runs in a
    // detached background task), never blocking the turn on network I/O.
    // A start URL that resolves to a black-hole address (TEST-NET-1,
    // RFC 5737) means the background crawl itself will fail quickly too,
    // but critically the *call under test* must not wait for that.
    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::WEB_CRAWL_TOOL_NAME.to_string(),
        arguments: serde_json::json!({
            "url": "http://192.0.2.1/",
            "destination": "/tmp/drift-web-crawl-test-dest"
        }),
    };
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
    let mut registry = ToolRegistry::new();
    registry.register(
        drift_tools::WEB_CRAWL_TOOL_NAME,
        drift_tools::tools::web::WebCrawlTool::new(true),
    );
    let session_manager = make_session_manager();
    let session = session_manager.create_session("t".to_string()).await;
    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(registry),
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

    let start = std::time::Instant::now();
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    let elapsed = start.elapsed();

    assert!(!result.is_error, "starting a crawl must succeed: {:?}", result.content);
    assert_eq!(result.content["status"], "started");
    assert!(
        result.content["task_id"].as_str().is_some(),
        "response must carry a task_id: {:?}",
        result.content
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "execute_special_tool must return immediately, took {elapsed:?}"
    );

    let tasks = session_manager.list_background_tasks(&session.id).await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].kind, "web_crawl");
}

/// Once a `web_crawl` background task completes (successfully or not)
/// and its summary is silently appended to history, a follow-up turn
/// must actually run -- mirroring the same requirement for `delegate`
/// completions (see `delegate_completion_launches_a_followup_turn_on_the_parent_session`).
/// A start URL resolving to a black-hole address (TEST-NET-1, RFC 5737)
/// makes the crawl itself fail fast and deterministically, without any
/// real network access; the mock provider's one queued response can
/// only be consumed by the follow-up turn, not by the crawl itself
/// (which never calls the LLM).
#[tokio::test]
async fn web_crawl_completion_launches_a_followup_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![GenerateResponse {
        text: "followup after crawl".to_string(),
        is_finished: true,
        ..Default::default()
    }]))) as Arc<Mutex<dyn TextGenerator>>;
    let mut registry = ToolRegistry::new();
    registry.register(
        drift_tools::WEB_CRAWL_TOOL_NAME,
        drift_tools::tools::web::WebCrawlTool::new(true),
    );
    state.tool_registry = Arc::new(registry);

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::WEB_CRAWL_TOOL_NAME.to_string(),
        arguments: serde_json::json!({
            // A closed local port refuses the connection immediately
            // (unlike a TEST-NET-1 black hole, which would silently
            // absorb packets for the crawl's full 30s connect timeout)
            // so the crawl fails fast and deterministically.
            "url": "http://127.0.0.1:1/",
            "destination": "/tmp/drift-web-crawl-followup-test-dest"
        }),
    };
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    assert!(!result.is_error, "starting a crawl must succeed: {:?}", result.content);

    let mut saw_followup = false;
    for _ in 0..150 {
        let messages = state.session_manager.get_messages(&session.id).await.unwrap();
        if messages.iter().any(|m| match m {
            Message::Assistant(a) => matches!(
                &a.content,
                LanguageModelResponseContentType::Text(t) if t == "followup after crawl"
            ),
            _ => false,
        }) {
            saw_followup = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_followup,
        "a follow-up turn must run on the session after a web_crawl completion's report \
             was appended"
    );
}
