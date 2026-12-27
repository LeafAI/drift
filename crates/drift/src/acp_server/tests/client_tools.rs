use super::*;

// ========================================================================
// `initialize` client-declared extension-tools `_meta` resolution
// ========================================================================
//
// Regression coverage for a real interop bug: the reference
// `acp-go-sdk` places a client's declared `clientTools` array under
// `clientCapabilities._meta.clientTools`, but `handle_initialize` used
// to only ever look at the request's own top-level `_meta.clientTools`
// -- a path no real client actually sent, so `client_ext_tools` was
// always empty regardless of session state, config, or anything else.

fn init_request_with_meta(
    meta: Option<serde_json::Map<String, serde_json::Value>>,
) -> InitializeRequest {
    InitializeRequest::new(1.into()).meta(meta)
}

fn init_request_with_capability_meta(
    meta: Option<serde_json::Map<String, serde_json::Value>>,
) -> InitializeRequest {
    InitializeRequest::new(1.into()).client_capabilities(
        agent_client_protocol::schema::v1::ClientCapabilities::new().meta(meta),
    )
}

fn client_tools_meta(names: &[&str]) -> serde_json::Map<String, serde_json::Value> {
    let mut meta = serde_json::Map::new();
    meta.insert(
        "clientTools".to_string(),
        serde_json::Value::Array(
            names.iter().map(|n| serde_json::json!({ "name": n, "description": "" })).collect(),
        ),
    );
    meta
}

#[test]
fn client_ext_tools_meta_source_prefers_client_capabilities_meta() {
    // This is the real client shape (acp-go-sdk): clientTools lives
    // under clientCapabilities._meta, not the request's own top-level
    // _meta.
    let req = init_request_with_capability_meta(Some(client_tools_meta(&["_screenshot"])));
    let resolved = AcpServer::client_ext_tools_meta_source(&req);
    let tools = drift_tools::parse_client_ext_tools(resolved);
    assert_eq!(tools.len(), 1, "must resolve clientTools from clientCapabilities._meta");
    assert_eq!(tools[0].name, "_screenshot");
}

#[test]
fn client_ext_tools_meta_source_falls_back_to_top_level_meta() {
    // A client following the alternate (top-level _meta) placement must
    // still work.
    let req = init_request_with_meta(Some(client_tools_meta(&["_legacy"])));
    let resolved = AcpServer::client_ext_tools_meta_source(&req);
    let tools = drift_tools::parse_client_ext_tools(resolved);
    assert_eq!(tools.len(), 1, "must fall back to the request's own top-level _meta");
    assert_eq!(tools[0].name, "_legacy");
}

#[test]
fn client_ext_tools_meta_source_prefers_capabilities_meta_when_both_present() {
    let mut req = init_request_with_capability_meta(Some(client_tools_meta(&["_from_caps"])));
    req.meta = Some(client_tools_meta(&["_from_top_level"]));
    let resolved = AcpServer::client_ext_tools_meta_source(&req);
    let tools = drift_tools::parse_client_ext_tools(resolved);
    assert_eq!(tools.len(), 1);
    assert_eq!(
        tools[0].name, "_from_caps",
        "clientCapabilities._meta must win when both are present"
    );
}

#[test]
fn client_ext_tools_meta_source_is_none_when_neither_present() {
    let req = init_request_with_meta(None);
    assert!(AcpServer::client_ext_tools_meta_source(&req).is_none());
}

#[tokio::test]
async fn handle_initialize_populates_client_ext_tools_from_client_capabilities_meta() {
    let responses = vec![];
    let mock = MockProvider::new(responses);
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

    // Real-client shape: clientTools under clientCapabilities._meta.
    let req = init_request_with_capability_meta(Some(client_tools_meta(&["_screenshot"])));
    let ext_tools =
        drift_tools::parse_client_ext_tools(AcpServer::client_ext_tools_meta_source(&req));
    *state.client_ext_tools.write().await = ext_tools;

    let declared = state.client_ext_tools.read().await.clone();
    assert_eq!(
        declared.len(),
        1,
        "handle_initialize's resolution must populate client_ext_tools from \
             clientCapabilities._meta, matching the real acp-go-sdk client shape"
    );
    assert_eq!(declared[0].name, "_screenshot");
}

fn planned_names(
    caps_val: Option<&ClientCapabilities>,
    ext: &[drift_tools::ClientExtTool],
    registry: &ToolRegistry,
    filter: Option<&[String]>,
) -> Vec<String> {
    AcpServer::plan_client_tools(caps_val, ext, registry, filter)
        .into_iter()
        .map(|t| t.tool_name)
        .collect()
}

#[test]
fn client_tools_absent_without_capabilities() {
    let registry = ToolRegistry::new();
    assert!(planned_names(None, &[], &registry, None).is_empty());
    let none = caps(false, false, false);
    assert!(planned_names(Some(&none), &[], &registry, None).is_empty());
}

#[test]
fn client_tools_gated_per_capability() {
    let registry = ToolRegistry::new();

    let read_only = caps(true, false, false);
    let names = planned_names(Some(&read_only), &[], &registry, None);
    assert_eq!(names, vec!["fs_read_text_file"]);

    let write_only = caps(false, true, false);
    let names = planned_names(Some(&write_only), &[], &registry, None);
    assert_eq!(names, vec!["fs_write_text_file"]);

    let terminal_only = caps(false, false, true);
    let names = planned_names(Some(&terminal_only), &[], &registry, None);
    assert_eq!(
        names,
        vec![
            "terminal_create",
            "terminal_output",
            "terminal_wait_for_exit",
            "terminal_kill",
            "terminal_release"
        ]
    );

    let all = caps(true, true, true);
    assert_eq!(planned_names(Some(&all), &[], &registry, None).len(), 7);
}

#[test]
fn client_ext_tools_included_and_wire_method_is_the_name() {
    let registry = ToolRegistry::new();
    let ext = vec![drift_tools::ClientExtTool {
        name: "_screenshot".to_string(),
        description: "take a screenshot".to_string(),
        input_schema: serde_json::json!({"type": "object", "properties": {}}),
    }];
    let planned =
        AcpServer::plan_client_tools(Some(&caps(false, false, false)), &ext, &registry, None);
    assert_eq!(planned.len(), 1);
    assert_eq!(planned[0].tool_name, "_screenshot");
    assert_eq!(planned[0].wire_method, "_screenshot");
    assert!(planned[0].description.contains("client-side"));
}

#[test]
fn client_tools_shadowed_by_registry_names_are_dropped() {
    // Built-in registry tools always win a name collision: a client
    // tool with the same name must not be advertised at all.
    let mut registry = ToolRegistry::new();
    registry.register("fs_read_text_file", MockTool);
    let all = caps(true, true, false);
    let names = planned_names(Some(&all), &[], &registry, None);
    assert_eq!(names, vec!["fs_write_text_file"], "shadowed name dropped: {names:?}");
}

#[test]
fn client_tools_respect_the_step_filter() {
    let registry = ToolRegistry::new();
    let all = caps(true, true, true);
    let filter = vec!["fs_read_text_file".to_string()];
    let names = planned_names(Some(&all), &[], &registry, Some(&filter));
    assert_eq!(names, vec!["fs_read_text_file"]);
}

#[test]
fn client_tool_wire_method_maps_catalog_and_ext_names_only() {
    assert_eq!(
        AcpServer::client_tool_wire_method("fs_read_text_file").as_deref(),
        Some("fs/read_text_file")
    );
    assert_eq!(
        AcpServer::client_tool_wire_method("terminal_wait_for_exit").as_deref(),
        Some("terminal/wait_for_exit")
    );
    assert_eq!(AcpServer::client_tool_wire_method("_custom_tool").as_deref(), Some("_custom_tool"));
    assert_eq!(AcpServer::client_tool_wire_method("file_read"), None);
    assert_eq!(AcpServer::client_tool_wire_method("srv__tool"), None);
}

/// A mock invoker recording invocations, standing in for a live client.
struct MockClientInvoker {
    calls: std::sync::Mutex<Vec<(String, Value)>>,
    reply: Result<Value, String>,
}

impl drift_tools::ClientToolInvoker for MockClientInvoker {
    fn invoke(
        &self,
        wire_method: &str,
        params: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + '_>>
    {
        self.calls.lock().unwrap().push((wire_method.to_string(), params));
        let reply = self.reply.clone();
        Box::pin(async move { reply })
    }
}

#[tokio::test]
async fn client_tool_call_routes_to_the_invoker_on_registry_miss() {
    let registry = Arc::new(ToolRegistry::new());
    let invoker = Arc::new(MockClientInvoker {
        calls: std::sync::Mutex::new(Vec::new()),
        reply: Ok(json!({"content": "file text from client"})),
    });
    let calls = vec![ToolCall {
        name: "fs_read_text_file".to_string(),
        arguments: json!({"path": "/w/main.rs"}),
        id: Some("c1".to_string()),
    }];
    let results = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &calls,
        None,
        false,
        None,
        SessionContext::test(),
        None,
        Duration::from_secs(1),
        Some(invoker.clone() as Arc<dyn drift_tools::ClientToolInvoker>),
    )
    .await;

    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "client call must succeed: {:?}", results[0]);
    assert_eq!(results[0].content, json!({"content": "file text from client"}));
    let recorded = invoker.calls.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "fs/read_text_file", "tool name mapped to wire method");
    assert_eq!(recorded[0].1["path"], "/w/main.rs");
}

#[tokio::test]
async fn client_tool_error_reply_becomes_an_error_result() {
    let registry = Arc::new(ToolRegistry::new());
    let invoker = Arc::new(MockClientInvoker {
        calls: std::sync::Mutex::new(Vec::new()),
        reply: Err("client rejected fs/write_text_file: permission denied".to_string()),
    });
    let calls = vec![ToolCall {
        name: "fs_write_text_file".to_string(),
        arguments: json!({"path": "/w/out.txt", "content": "hi"}),
        id: Some("c2".to_string()),
    }];
    let results = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &calls,
        None,
        false,
        None,
        SessionContext::test(),
        None,
        Duration::from_secs(1),
        Some(invoker as Arc<dyn drift_tools::ClientToolInvoker>),
    )
    .await;
    assert!(results[0].is_error);
    assert!(
        results[0].content["error"].as_str().unwrap().contains("permission denied"),
        "client's error must reach the model: {:?}",
        results[0]
    );
}

#[tokio::test]
async fn client_tool_name_without_invoker_still_fails_as_not_found() {
    // No live connection (chat mode / tests): a client-tool name must
    // fall through to the normal not-found path, not panic or hang.
    let registry = Arc::new(ToolRegistry::new());
    let calls = vec![ToolCall {
        name: "fs_read_text_file".to_string(),
        arguments: json!({"path": "/w/main.rs"}),
        id: Some("c3".to_string()),
    }];
    let results = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &calls,
        None,
        false,
        None,
        SessionContext::test(),
        None,
        Duration::from_secs(1),
        None,
    )
    .await;
    assert!(results[0].is_error);
    assert!(
        results[0].content["error"].as_str().unwrap().contains("Tool not found"),
        "got: {:?}",
        results[0]
    );
}

#[tokio::test]
async fn registry_tool_shadows_a_client_tool_name_in_routing() {
    // Even with an invoker present, a registry hit must win: the
    // built-in executes and the invoker is never consulted.
    let mut registry = ToolRegistry::new();
    registry.register("fs_read_text_file", MockTool);
    let registry = Arc::new(registry);
    let invoker = Arc::new(MockClientInvoker {
        calls: std::sync::Mutex::new(Vec::new()),
        reply: Ok(json!({"from": "client"})),
    });
    let calls = vec![ToolCall {
        name: "fs_read_text_file".to_string(),
        arguments: json!({}),
        id: Some("c4".to_string()),
    }];
    let results = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &calls,
        None,
        false,
        None,
        SessionContext::test(),
        None,
        Duration::from_secs(1),
        Some(invoker.clone() as Arc<dyn drift_tools::ClientToolInvoker>),
    )
    .await;
    assert!(!results[0].is_error);
    assert!(invoker.calls.lock().unwrap().is_empty(), "invoker must not be consulted");
}
