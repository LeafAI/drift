use super::*;

#[tokio::test]
async fn connect_acp_mcp_servers_connects_stdio_and_http_skips_others() {
    use agent_client_protocol::schema::v1::{HttpHeader, McpServerHttp, McpServerStdio};

    let mock = RecordingMcpClient::new(Vec::new());
    let mock = Arc::new(mock);
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(MockProvider::new(vec![])));
    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>,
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

    let stdio = McpServer::Stdio(
        McpServerStdio::new("fs", "/usr/bin/mcp-fs")
            .args(vec!["--root".to_string(), "/tmp".to_string()]),
    );
    let http = McpServer::Http({
        let mut h = McpServerHttp::new("remote", "https://example.com/mcp");
        h.headers = vec![HttpHeader::new("Authorization", "Bearer xyz")];
        h
    });

    AcpServer::connect_acp_mcp_servers(&state, &[stdio, http]).await;

    let stdio_connects = mock.stdio_connects.lock().unwrap();
    assert_eq!(stdio_connects.len(), 1);
    assert_eq!(stdio_connects[0].0, "fs");
    assert_eq!(stdio_connects[0].1, "/usr/bin/mcp-fs");
    assert_eq!(stdio_connects[0].2, vec!["--root".to_string(), "/tmp".to_string()]);

    let http_connects = mock.http_connects.lock().unwrap();
    assert_eq!(http_connects.len(), 1);
    assert_eq!(http_connects[0].0, "remote");
    assert_eq!(http_connects[0].1, "https://example.com/mcp");
    assert_eq!(http_connects[0].2, Some("Bearer xyz".to_string()));
}

fn stdio_config(name: &str, command: &str) -> McpServerConfig {
    McpServerConfig {
        name: name.to_string(),
        transport: McpTransport::Stdio,
        command: command.to_string(),
        args: vec![],
        url: None,
        auth_header: None,
        description: None,
        enabled: true,
        env: HashMap::new(),
        ..Default::default()
    }
}

#[tokio::test]
async fn apply_mcp_reconcile_connects_new_servers() {
    let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
    let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
    let mut watch = McpConfigWatch::default();

    apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;

    assert_eq!(mock.stdio_connects.lock().unwrap().len(), 1);
    assert_eq!(mock.stdio_connects.lock().unwrap()[0].0, "fs");
    assert!(watch.managed.contains_key("fs"));
}

#[tokio::test]
async fn apply_mcp_reconcile_skips_unchanged_and_disconnects_removed() {
    let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
    let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
    let mut watch = McpConfigWatch::default();

    apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
    // Second reconcile with the SAME config must not reconnect.
    apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
    assert_eq!(mock.stdio_connects.lock().unwrap().len(), 1, "unchanged server not reconnected");

    // Removing the server from desired set disconnects it.
    apply_mcp_reconcile(&manager, &mut watch, vec![]).await;
    assert_eq!(mock.disconnects.lock().unwrap().clone(), vec!["fs".to_string()]);
    assert!(!watch.managed.contains_key("fs"));
}

#[tokio::test]
async fn apply_mcp_reconcile_reconnects_changed_server() {
    let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
    let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
    let mut watch = McpConfigWatch::default();

    apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
    // Same name, different command → disconnect old, connect new.
    apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs2")]).await;

    assert_eq!(mock.disconnects.lock().unwrap().clone(), vec!["fs".to_string()]);
    let connects = mock.stdio_connects.lock().unwrap();
    assert_eq!(connects.len(), 2);
    assert_eq!(connects[1].1, "/bin/fs2");
}

#[tokio::test]
async fn apply_mcp_reconcile_disconnects_disabled_server() {
    let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
    let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
    let mut watch = McpConfigWatch::default();

    apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
    let mut disabled = stdio_config("fs", "/bin/fs");
    disabled.enabled = false;
    apply_mcp_reconcile(&manager, &mut watch, vec![disabled]).await;

    assert_eq!(mock.disconnects.lock().unwrap().clone(), vec!["fs".to_string()]);
    assert!(!watch.managed.contains_key("fs"));
}

#[tokio::test]
async fn failed_connect_is_queued_and_retried_until_it_connects() {
    // A server that fails to connect must land on the connecting queue
    // (not `managed`) and be picked up by a later retry pass once it
    // becomes available — without any config change.
    let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
    mock.failing.lock().unwrap().insert("fs".to_string());
    let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
    let mut watch = McpConfigWatch::default();

    apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
    assert!(watch.pending.contains_key("fs"), "failed connect must be queued");
    assert!(!watch.managed.contains_key("fs"), "failed connect must not be managed");

    // Retry passes keep failing while the server is unavailable.
    retry_pending_mcp_servers(&manager, &mut watch).await;
    assert!(watch.pending.contains_key("fs"));
    assert!(!watch.managed.contains_key("fs"));

    // The server comes up: the next retry pass connects it and removes
    // it from the queue.
    mock.failing.lock().unwrap().remove("fs");
    retry_pending_mcp_servers(&manager, &mut watch).await;
    assert!(!watch.pending.contains_key("fs"), "connected server must leave the queue");
    assert!(watch.managed.contains_key("fs"));
    assert_eq!(
        mock.stdio_connects.lock().unwrap().len(),
        3,
        "one reconcile attempt + two retry passes"
    );
}

#[tokio::test]
async fn queued_server_is_dropped_when_removed_from_config() {
    let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
    mock.failing.lock().unwrap().insert("fs".to_string());
    let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
    let mut watch = McpConfigWatch::default();

    apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
    assert!(watch.pending.contains_key("fs"));

    // Server removed from config while queued: dropped from the queue,
    // never retried again.
    apply_mcp_reconcile(&manager, &mut watch, vec![]).await;
    assert!(!watch.pending.contains_key("fs"));
    retry_pending_mcp_servers(&manager, &mut watch).await;
    assert_eq!(mock.stdio_connects.lock().unwrap().len(), 1, "no retry after removal");
}

#[tokio::test(start_paused = true)]
async fn hanging_connect_times_out_and_stays_queued() {
    // A connect that never completes must be abandoned after
    // MCP_CONNECT_TIMEOUT and stay on the queue — with paused time the
    // timeout fires immediately, so this asserts the timeout wiring
    // without waiting 5 real seconds.
    let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
    mock.hanging.lock().unwrap().insert("fs".to_string());
    let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
    let mut watch = McpConfigWatch::default();

    apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
    assert!(watch.pending.contains_key("fs"), "timed-out connect must stay queued");
    assert!(!watch.managed.contains_key("fs"));

    // Same for the sequential retry pass: it must complete (not hang)
    // and leave the server queued.
    retry_pending_mcp_servers(&manager, &mut watch).await;
    assert!(watch.pending.contains_key("fs"));
    assert!(!watch.managed.contains_key("fs"));
}
