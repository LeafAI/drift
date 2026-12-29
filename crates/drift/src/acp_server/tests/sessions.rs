use super::*;

#[test]
fn historical_delegations_exclude_unrelated_content_and_invalid_paths() {
    let root = tempfile::tempdir().unwrap();
    let store = drift_core::SessionStore::new(root.path(), "fixture", "s1").unwrap();
    let write = |file: &str, value: Value| {
        std::fs::write(store.session_dir().join(file), value.to_string()).unwrap();
    };
    write(
        "metadata.json",
        json!({"id":"s1","name":"Example","created_at":"2026-12-01",
            "status":"Active","project_name":"fixture","config":{}}),
    );
    write(
        "messages.json",
        json!([
            {"role":"tool_call","tool_name":"delegate","tool_call_id":"c1","input":{"prompt":"private"}},
            {"role":"tool","tool_name":"delegate","tool_call_id":"c1","output":{"sub_session_id":"child","text":"private"}},
            {"role":"tool_call","tool_name":"read","tool_call_id":"c2","input":{}}
        ]),
    );
    let rows = AcpServer::historical_delegations(root.path(), "fixture", "s1").unwrap();
    assert_eq!(
        rows,
        vec![json!({"id":"c1","title":"delegate","status":"completed","targetSessionId":"child"})]
    );
    assert!(AcpServer::historical_delegations(root.path(), "../fixture", "s1").is_none());
    assert!(AcpServer::historical_delegations(root.path(), "fixture", "missing").is_none());
}

// ========================================================================
// Pre-restore Session Tests (--session CLI flag)
// ========================================================================

#[tokio::test]
async fn test_pre_restore_session_no_create_when_not_on_disk() {
    let state = ServerState {
        provider_config: None,
        provider: Arc::new(Mutex::new(MockProvider::new(vec![]))),
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
        session_manager: make_session_manager(),
        acp_binding: make_acp_binding(),
        workflow_definition: None,
        preload_session_id: Some("preload-test-session".to_string()),
        stream: false,
        compaction: CompactionConfig::default(),
        context_window: 0,
        cancellations: Default::default(),
        connections: Default::default(),
        turn_timeout: None,
        model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
        api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        permissions: Default::default(),
        system_prompt: "PRELOAD-AGENT-PROMPT".to_string(),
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

    // Verify session does NOT exist before pre-restore
    let sid = DriftSessionId("preload-test-session".to_string());
    assert!(!state.session_manager.session_exists(&sid).await);

    AcpServer::pre_restore_session(&state).await;

    // Session must NOT be created — `--session` is resume-only now.
    assert!(!state.session_manager.session_exists(&sid).await);
}

#[tokio::test]
async fn test_pre_restore_session_none_is_noop() {
    let state = ServerState {
        provider_config: None,
        provider: Arc::new(Mutex::new(MockProvider::new(vec![]))),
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

    // Should not panic or create any sessions
    AcpServer::pre_restore_session(&state).await;
}

#[tokio::test]
async fn test_pre_restore_session_skips_when_already_in_memory() {
    let state = ServerState {
        provider_config: None,
        provider: Arc::new(Mutex::new(MockProvider::new(vec![]))),
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
        session_manager: make_session_manager(),
        acp_binding: make_acp_binding(),
        workflow_definition: None,
        preload_session_id: Some("already-loaded".to_string()),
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

    // Create session in memory first
    let sid = DriftSessionId("already-loaded".to_string());
    state.session_manager.create_session_with_id("already-loaded", "Existing".to_string()).await;
    assert!(state.session_manager.session_exists(&sid).await);

    // Pre-restore should see session exists and skip
    AcpServer::pre_restore_session(&state).await;

    // Should still exist with exactly the messages we added (no extra system message)
    assert!(state.session_manager.session_exists(&sid).await);
}

// ========================================================================
// session/load semantics — must NOT create a blank session for unknown IDs
// ========================================================================

#[tokio::test]
async fn test_session_loadable_false_for_unknown_id_and_does_not_create() {
    let state = ServerState {
        provider_config: None,
        provider: Arc::new(Mutex::new(MockProvider::new(vec![]))),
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

    let sid = DriftSessionId("never-created".to_string());
    assert!(!state.session_manager.session_exists(&sid).await);

    // Unknown ID is not loadable...
    assert!(!AcpServer::session_loadable(&state, "never-created").await);

    // ...and the check must not have created a blank session as a side effect.
    assert!(!state.session_manager.session_exists(&sid).await);
}

#[tokio::test]
async fn test_session_loadable_true_for_in_memory_session() {
    let state = ServerState {
        provider_config: None,
        provider: Arc::new(Mutex::new(MockProvider::new(vec![]))),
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

    state.session_manager.create_session_with_id("live-session", "Existing".to_string()).await;

    assert!(AcpServer::session_loadable(&state, "live-session").await);
}

#[test]
fn test_acp_server_stores_preload_session_id() {
    let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
    let registry = ToolRegistry::new();
    let mcp_manager = McpClientManager::new();
    let session_manager = make_session_manager();

    let server = AcpServer::new(
        config,
        registry,
        mcp_manager,
        session_manager,
        None,
        Some("my-session".to_string()),
        false,
        CompactionConfig::default(),
        PermissionRuntime::default(),
        String::new(),
        None,
        MemoryBinding::empty(),
        crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
        Default::default(),
        Duration::from_secs(30),
        std::sync::Arc::new(crate::config::DriftConfig::default()),
    )
    .unwrap();
    assert_eq!(server.state().preload_session_id, Some("my-session".to_string()));
}

#[test]
fn test_acp_server_preload_session_id_none_by_default() {
    let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
    let registry = ToolRegistry::new();
    let mcp_manager = McpClientManager::new();
    let session_manager = make_session_manager();

    let server = AcpServer::new(
        config,
        registry,
        mcp_manager,
        session_manager,
        None,
        None,
        false,
        CompactionConfig::default(),
        PermissionRuntime::default(),
        String::new(),
        None,
        MemoryBinding::empty(),
        crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
        Default::default(),
        Duration::from_secs(30),
        std::sync::Arc::new(crate::config::DriftConfig::default()),
    )
    .unwrap();
    assert_eq!(server.state().preload_session_id, None);
}

#[tokio::test]
async fn a_launcher_that_goes_stops_everything_its_session_had_going() {
    let state = crate::acp_server::tests_support::state();
    let manager = state.session_manager.clone();
    let (id, other) =
        (manager.create_session("a".into()).await.id, manager.create_session("b".into()).await.id);
    let (first, second) = (
        ConnectionEpoch::new(ConnectionMeta::default()),
        ConnectionEpoch::new(ConnectionMeta::default()),
    );
    let (_, wakeup, _) =
        manager.register_background_task(&id, "schedule_wakeup", "later".into()).await;
    let (_, others, _) =
        manager.register_background_task(&other, "schedule_wakeup", "later".into()).await;
    let sub = DriftSessionId("sub".into());
    let (_, delegation, _mailbox, _) =
        manager.register_delegation(&id, "1".into(), sub.clone(), "p".into(), None).await;
    let (_, nested, _) = manager.register_background_task(&sub, "shell_exec", "x".into()).await;

    // The next launcher comes before the first has gone: what the first had going stops, and the
    // session ends with the last of them.
    state.connections.register(&id.0, &first, true, || {}).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    state.connections.register(&id.0, &second, true, || {}).await;
    let (_, later, _) = manager.register_background_task(&id, "shell_exec", "y".into()).await;
    AcpServer::remove_connections_for_epoch(&state, &first).await;
    assert!(wakeup.is_cancelled() && delegation.is_cancelled() && nested.is_cancelled());
    assert!(manager.session_exists(&id).await && !later.is_cancelled());

    AcpServer::remove_connections_for_epoch(&state, &second).await;
    assert!(later.is_cancelled());
    assert!(!manager.session_exists(&id).await);
    assert!(!others.is_cancelled() && manager.session_exists(&other).await);
}

#[tokio::test]
async fn a_launcher_that_left_while_its_session_was_being_made_leaves_nothing() {
    let state = crate::acp_server::tests_support::state();
    let manager = state.session_manager.clone();
    let id = manager.create_session("a".into()).await.id;
    let epoch = ConnectionEpoch::new(ConnectionMeta::default());
    epoch.mark_local();
    let line = json!({"params": {"_meta": {"cc.leafai/env": {"TASK_TOKEN": "s3cr3t"}}}});
    let line = epoch.hold_env(line.to_string());
    assert!(!line.contains("s3cr3t"), "{line}");
    let mut request: Value = serde_json::from_str(&line).unwrap();
    let meta = request["params"]["_meta"].as_object_mut().unwrap();
    meta.insert("cc.leafai/endOnDisconnect".into(), true.into());

    // The connection is cleaned up before the request that opens the session gets this far.
    AcpServer::remove_connections_for_epoch(&state, &epoch).await;
    AcpServer::take_attach_meta(&state, &id, Some(meta), &epoch).await;
    assert!(!manager.session_exists(&id).await);
    assert!(manager.session_env(&id).is_empty());
}

#[test]
fn variables_of_a_client_that_is_not_local_are_taken_out_and_dropped() {
    let epoch = ConnectionEpoch::new(ConnectionMeta::default());
    let line = json!({"params": {"_meta": {"cc.leafai/env": {"A": "s3cr3t"}}}}).to_string();
    let line = epoch.hold_env(line);
    assert!(!line.contains("s3cr3t"), "{line}");
    let request: Value = serde_json::from_str(&line).unwrap();
    let number = request["params"]["_meta"]["cc.leafai/env"].as_str().unwrap();
    assert!(epoch.held_env(number).is_none());
}
