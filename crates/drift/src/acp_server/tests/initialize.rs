use super::*;

#[tokio::test]
async fn initialize_meta_tool_names_includes_connected_mcp_tools() {
    let mcp = RecordingMcpClient::new(vec![mcp_tool_info("contexts__status")]);
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let state = make_state_with_parts(empty_mock_provider(), Arc::new(registry), Arc::new(mcp));

    let names = AcpServer::initialize_meta_tool_names(&state).await;
    assert!(names.contains(&"mock_tool".to_string()), "registry tool: {:?}", names);
    assert!(
        names.contains(&"contexts__status".to_string()),
        "mcp tool in initialize _meta: {:?}",
        names
    );
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "names sorted");
}

#[tokio::test]
async fn initialize_lists_exactly_the_tools_the_model_is_offered() {
    let mcp = RecordingMcpClient::new(vec![mcp_tool_info("contexts__status")]);
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let state = make_state_with_parts(empty_mock_provider(), Arc::new(registry), Arc::new(mcp));

    let advertised = AcpServer::initialize_meta_tool_names(&state).await;
    let mut offered: Vec<String> =
        AcpServer::build_llm_tool_list(&state, None, SessionContext::test())
            .await
            .tools
            .lock()
            .unwrap()
            .iter()
            .map(|t| t.name.clone())
            .collect();
    offered.sort();
    assert_eq!(
        advertised, offered,
        "what initialize says the agent has must be what the model is given"
    );
}

#[tokio::test]
async fn initialize_lists_every_intercepted_tool_including_code_exec() {
    let state = make_state_with_parts(
        empty_mock_provider(),
        Arc::new(ToolRegistry::new()),
        Arc::new(RecordingMcpClient::new(vec![])),
    );
    let names = AcpServer::initialize_meta_tool_names(&state).await;
    for tool in [
        "ask_user",
        "code_exec",
        "plan",
        "compact",
        "schedule_wakeup",
        "session_info_update",
        "delegate",
        "delegation_check",
    ] {
        assert!(names.contains(&tool.to_string()), "{tool} missing from {names:?}");
    }
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "still sorted");
    let unique: std::collections::HashSet<_> = names.iter().collect();
    assert_eq!(unique.len(), names.len(), "no name listed twice: {names:?}");
}

#[tokio::test]
async fn a_registry_tool_named_like_an_intercepted_one_is_listed_once() {
    struct Plan;
    impl DriftTool for Plan {
        fn name(&self) -> &str {
            "plan"
        }
        fn description(&self) -> &str {
            "a registry tool that happens to share a name with the intercepted `plan`"
        }
        fn execute(
            &self,
            _input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(serde_json::json!({}))
        }
    }
    let mut registry = ToolRegistry::new();
    registry.register("plan", Plan);
    let state = make_state_with_parts(
        empty_mock_provider(),
        Arc::new(registry),
        Arc::new(RecordingMcpClient::new(vec![])),
    );
    let names = AcpServer::initialize_meta_tool_names(&state).await;
    assert_eq!(names.iter().filter(|n| *n == "plan").count(), 1, "{names:?}");
}

#[tokio::test]
async fn initialize_omits_code_exec_when_code_mode_is_off() {
    let mut state = make_state_with_parts(
        empty_mock_provider(),
        Arc::new(ToolRegistry::new()),
        Arc::new(RecordingMcpClient::new(vec![])),
    );
    state.config =
        Arc::new(crate::config::DriftConfig { code_mode: Some(false), ..Default::default() });
    let names = AcpServer::initialize_meta_tool_names(&state).await;
    assert!(!names.contains(&"code_exec".to_string()), "{names:?}");
    assert!(names.contains(&"plan".to_string()), "the other intercepted tools stay: {names:?}");
}

#[tokio::test]
async fn initialize_does_not_list_a_tool_the_worker_policy_forbids() {
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let mut state = make_state_with_parts(
        empty_mock_provider(),
        Arc::new(registry),
        Arc::new(RecordingMcpClient::new(vec![])),
    );
    let policy = drift_core::WorkerPolicy {
        disabled_tools: vec!["delegate".into(), "mock_tool".into()],
        ..Default::default()
    };
    state.config = Arc::new(crate::config::DriftConfig {
        worker_policy: Some(Arc::new(policy)),
        ..Default::default()
    });
    let names = AcpServer::initialize_meta_tool_names(&state).await;
    assert!(!names.contains(&"delegate".to_string()), "{names:?}");
    assert!(!names.contains(&"mock_tool".to_string()), "{names:?}");
    assert!(names.contains(&"plan".to_string()), "{names:?}");
    let mut offered: Vec<String> =
        AcpServer::build_llm_tool_list(&state, None, SessionContext::test())
            .await
            .tools
            .lock()
            .unwrap()
            .iter()
            .map(|t| t.name.clone())
            .collect();
    offered.sort();
    assert_eq!(names, offered, "under a policy too, the list is what the model is offered");
}

#[test]
fn advertised_config_options_meta_documents_the_system_prompt_config_id() {
    let meta = AcpServer::advertised_config_options_meta();
    let entries = meta.as_array().expect("configOptions must be a JSON array");
    let system_prompt =
        entries.iter().find(|e| e["id"] == AcpServer::SYSTEM_PROMPT_CONFIG_ID).expect(
            "the system_prompt config id must be advertised in initialize's _meta.configOptions",
        );
    assert_eq!(system_prompt["type"], "string");
    let description = system_prompt["description"].as_str().unwrap();
    assert!(description.contains("set_config_option"));
    assert!(
        description.contains("empty") && description.contains("default"),
        "the advertised description must document the blank-value revert-to-default \
             behavior, so a client can discover it without reading drift's source: {description}"
    );
}

// ========================================================================
// session/set_mode broadcast (SessionModeState) tests
// ========================================================================

#[tokio::test]
async fn build_session_mode_state_lists_all_five_modes_and_reports_the_default() {
    let mut state = make_timeout_server_state();
    state.permissions = crate::acp_permission::PermissionRuntime::new(
        crate::config::PermissionMode::Enforce,
        drift_core::permissions::PermissionSet::new(),
    );

    let mode_state = AcpServer::build_session_mode_state(&state, "sess-modes-1").await;
    assert_eq!(mode_state.current_mode_id.0.as_ref(), "enforce");
    assert_eq!(mode_state.available_modes.len(), 5, "all five modes must be advertised");
    let ids: Vec<&str> = mode_state.available_modes.iter().map(|m| m.id.0.as_ref()).collect();
    for expected in ["enforce", "ask", "bypass", "plan", "auto_approve"] {
        assert!(ids.contains(&expected), "{expected} missing from advertised modes: {ids:?}");
    }
    // Every advertised mode must carry a non-empty description so a
    // client rendering a mode picker has something to show.
    for mode in &mode_state.available_modes {
        assert!(
            mode.description.as_deref().is_some_and(|d| !d.is_empty()),
            "mode {} must have a description",
            mode.id.0
        );
    }
}

#[tokio::test]
async fn build_session_mode_state_reports_a_session_specific_override() {
    let mut state = make_timeout_server_state();
    state.permissions = crate::acp_permission::PermissionRuntime::new(
        crate::config::PermissionMode::Enforce,
        drift_core::permissions::PermissionSet::new(),
    );
    state.permissions.set_mode_override("sess-modes-2", crate::config::PermissionMode::Plan).await;

    let mode_state = AcpServer::build_session_mode_state(&state, "sess-modes-2").await;
    assert_eq!(
        mode_state.current_mode_id.0.as_ref(),
        "plan",
        "current_mode_id must reflect the session's override, not the server default"
    );

    // A different session with no override still reports the default.
    let other = AcpServer::build_session_mode_state(&state, "sess-modes-other").await;
    assert_eq!(other.current_mode_id.0.as_ref(), "enforce");
}
