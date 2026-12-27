use super::*;

#[test]
fn parse_plan_op_add_and_close_and_list() {
    let add = AcpServer::parse_plan_op(&serde_json::json!({"op": "add", "content": "x"})).unwrap();
    assert!(matches!(add, drift_core::plan::PlanOp::Add { .. }));
    let close = AcpServer::parse_plan_op(&serde_json::json!({"op": "close", "id": 3})).unwrap();
    assert!(matches!(close, drift_core::plan::PlanOp::Close { id: 3 }));
    let list = AcpServer::parse_plan_op(&serde_json::json!({"op": "list"})).unwrap();
    assert!(matches!(list, drift_core::plan::PlanOp::List));
}

#[test]
fn parse_plan_op_update_maps_status_enum() {
    let upd = AcpServer::parse_plan_op(
        &serde_json::json!({"op": "update", "id": 1, "status": "in_progress"}),
    )
    .unwrap();
    match upd {
        drift_core::plan::PlanOp::Update { id, status, .. } => {
            assert_eq!(id, 1);
            assert_eq!(status, Some(drift_core::plan::PlanItemStatus::InProgress));
        }
        _ => panic!("expected update"),
    }
}

#[test]
fn parse_plan_op_rejects_unknown_op_and_missing_id() {
    assert!(AcpServer::parse_plan_op(&serde_json::json!({"op": "bogus"})).is_err());
    assert!(AcpServer::parse_plan_op(&serde_json::json!({"op": "close"})).is_err());
}

#[tokio::test]
async fn plan_tool_call_is_intercepted_and_persisted() {
    use drift_provider::{GenerateResponse, ToolCall, ToolResult};

    // Turn 1: provider returns a `plan` tool call with op=add, content="do X"
    // along with a pre-executed placeholder result (simulating aisdk behavior).
    let first = GenerateResponse {
        provider_replay: None,
        text: String::new(),
        tool_calls: vec![ToolCall {
            name: drift_tools::PLAN_TOOL_NAME.into(),
            arguments: serde_json::json!({"op": "add", "content": "do X"}),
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
    // Turn 2: close the item (id 1) so no open items remain. This keeps
    // the test focused on interception + persistence.
    let close = GenerateResponse {
        provider_replay: None,
        text: String::new(),
        tool_calls: vec![ToolCall {
            name: drift_tools::PLAN_TOOL_NAME.into(),
            arguments: serde_json::json!({"op": "close", "id": 1}),
            id: Some("p2".into()),
        }],
        tool_results: vec![ToolResult {
            name: drift_tools::PLAN_TOOL_NAME.into(),
            content: serde_json::json!({ "note": "intercepted" }),
            is_error: false,
            id: Some("p2".into()),
        }],
        is_finished: false,
        truncated: false,
        reasoning_content: None,
        usage: None,
        model_used: None,
    };
    // Turn 3: no tool calls -> text "done", turn ends (no open items).
    let final_resp = GenerateResponse { text: "done".into(), ..Default::default() };

    let mock = MockProvider::new(vec![first, close, final_resp]);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));

    let session_manager = make_session_manager();
    let session_id = DriftSessionId("plan-intercept-test".to_string());
    session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
    session_manager.add_message(&session_id, Message::User("plan something".into())).await.unwrap();

    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
        session_manager: session_manager.clone(),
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

    let out = AcpServer::run_tool_calling_loop(state.clone(), &session_id, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(out, "done");
    let plan = state.session_manager.get_plan(&session_id).await.unwrap();
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].content, "do X");
}

#[tokio::test]
async fn plan_special_tool_add_update_close_return_only_the_affected_item() {
    let state = make_state_with_parts(
        empty_mock_provider(),
        Arc::new(ToolRegistry::new()),
        Arc::new(McpClientManager::new()),
    );
    let session_id = DriftSessionId("plan-item-shape-test".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;

    let add_call = ToolCall {
        name: drift_tools::PLAN_TOOL_NAME.into(),
        arguments: json!({"op": "add", "content": "first task"}),
        id: Some("p1".into()),
    };
    let add_result =
        AcpServer::execute_special_tool(&state, &session_id, &None, &None, None, None, &add_call)
            .await;
    assert!(!add_result.is_error);
    let obj = add_result.content.as_object().expect("object content");
    assert!(obj.contains_key("item"), "add must return {{item}}, got: {:?}", obj);
    assert!(!obj.contains_key("plan"), "add must not return the full plan: {:?}", obj);
    let item = &obj["item"];
    assert_eq!(item["content"], "first task");
    assert_eq!(item["id"], 1);
    assert_eq!(item["status"], "open");

    let update_call = ToolCall {
        name: drift_tools::PLAN_TOOL_NAME.into(),
        arguments: json!({"op": "update", "id": 1, "status": "in_progress"}),
        id: Some("p2".into()),
    };
    let update_result = AcpServer::execute_special_tool(
        &state,
        &session_id,
        &None,
        &None,
        None,
        None,
        &update_call,
    )
    .await;
    assert!(!update_result.is_error);
    let obj = update_result.content.as_object().expect("object content");
    assert!(obj.contains_key("item"), "update must return {{item}}, got: {:?}", obj);
    assert_eq!(obj["item"]["content"], "first task", "content survives an unrelated update");
    assert_eq!(obj["item"]["status"], "in_progress");

    let close_call = ToolCall {
        name: drift_tools::PLAN_TOOL_NAME.into(),
        arguments: json!({"op": "close", "id": 1}),
        id: Some("p3".into()),
    };
    let close_result =
        AcpServer::execute_special_tool(&state, &session_id, &None, &None, None, None, &close_call)
            .await;
    assert!(!close_result.is_error);
    let obj = close_result.content.as_object().expect("object content");
    assert!(obj.contains_key("item"), "close must return {{item}}, got: {:?}", obj);
    assert_eq!(obj["item"]["content"], "first task", "close must echo the item's title/content");
    assert_eq!(obj["item"]["status"], "closed");

    // `list` remains a genuine read of everything.
    let list_call = ToolCall {
        name: drift_tools::PLAN_TOOL_NAME.into(),
        arguments: json!({"op": "list"}),
        id: Some("p4".into()),
    };
    let list_result =
        AcpServer::execute_special_tool(&state, &session_id, &None, &None, None, None, &list_call)
            .await;
    assert!(!list_result.is_error);
    let obj = list_result.content.as_object().expect("object content");
    assert!(obj.contains_key("plan"), "list must return {{plan}}, got: {:?}", obj);
    assert!(!obj.contains_key("item"), "list must not return a single item: {:?}", obj);
    assert_eq!(obj["plan"].as_array().unwrap().len(), 1);
}
