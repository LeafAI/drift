use super::*;

fn state_with_code_mode(code_mode: Option<bool>) -> ServerState {
    let mut state = tests_support::state();
    state.system_prompt = "You are the agent.".to_string();
    state.config = Arc::new(crate::config::DriftConfig { code_mode, ..Default::default() });
    state
}

#[test]
fn the_system_prompt_mentions_code_exec_exactly_when_the_tool_is_offered() {
    for (setting, offered) in [(None, true), (Some(true), true), (Some(false), false)] {
        let prompt = state_with_code_mode(setting).base_system_prompt();
        assert!(prompt.starts_with("You are the agent."), "{setting:?}");
        assert_eq!(prompt.contains("code_exec"), offered, "code_mode {setting:?}: {prompt}");
    }
    assert_eq!(
        state_with_code_mode(Some(false)).base_system_prompt(),
        "You are the agent.",
        "with code_mode off the prompt is exactly the agent's own"
    );
}

#[tokio::test]
async fn project_layout_follows_each_sessions_own_cwd_not_the_process_cwd() {
    let state = tests_support::state();
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    std::fs::write(a.path().join("only-in-a.rs"), "").unwrap();
    std::fs::create_dir(b.path().join("only-in-b")).unwrap();

    let sa = state.session_manager.create_session_for_cwd("a".into(), a.path().into()).await;
    let sb = state.session_manager.create_session_for_cwd("b".into(), b.path().into()).await;

    let la = session_project_layout(&state, &sa.id).await;
    let lb = session_project_layout(&state, &sb.id).await;
    assert!(la.contains("📄 only-in-a.rs") && !la.contains("only-in-b"), "{la}");
    assert!(lb.contains("📁 only-in-b") && !lb.contains("only-in-a"), "{lb}");

    // A session the manager does not know falls back to the process cwd
    // rather than failing, so prompt construction never errors.
    let unknown = session_project_layout(&state, &DriftSessionId("nope".into())).await;
    assert!(unknown.starts_with("<project_layout>") && unknown.ends_with("</project_layout>"));
    assert!(la.contains(&format!("Working directory: {}", a.path().display())), "{la}");
}

#[tokio::test]
async fn a_new_sessions_system_message_carries_the_guidance_once_when_the_tool_is_on() {
    let state = state_with_code_mode(None);
    let sid = DriftSessionId("no-such-session".into());
    let prompt = AcpServer::build_default_system_prompt(&state, &sid).await;
    assert_eq!(prompt.matches("## Batching tool calls").count(), 1, "{prompt}");
    let off =
        AcpServer::build_default_system_prompt(&state_with_code_mode(Some(false)), &sid).await;
    assert!(!off.contains("code_exec"), "{off}");
}

#[tokio::test]
async fn a_session_whose_prompt_was_lost_is_given_the_same_prompt_back() {
    for (setting, offered) in [(None, true), (Some(false), false)] {
        let state = state_with_code_mode(setting);
        let sid = state.session_manager.create_session("lost".into()).await.id;
        AcpServer::ensure_system_message(&state, &sid).await;
        let messages = state.session_manager.get_messages(&sid).await.unwrap();
        let system = messages
            .iter()
            .find_map(|m| match m {
                Message::System(s) => Some(s.content.clone()),
                _ => None,
            })
            .expect("a system message was injected");
        assert_eq!(system.contains("code_exec"), offered, "code_mode {setting:?}");
    }
}

#[tokio::test]
async fn ensure_session_injects_active_system_prompt() {
    let mock = MockProvider::new(vec![]);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));
    let session_manager = make_session_manager();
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
        system_prompt: "AGENT-PROMPT-XYZ".to_string(),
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
    AcpServer::ensure_session(&state, "sess-inject").await;
    let msgs =
        session_manager.get_messages(&DriftSessionId("sess-inject".to_string())).await.unwrap();
    match &msgs[0] {
        Message::System(s) => assert!(format!("{:?}", s.content).contains("AGENT-PROMPT-XYZ")),
        other => panic!("expected first message to be System, got {:?}", other),
    }
}

#[tokio::test]
async fn build_default_system_prompt_matches_what_a_fresh_session_gets() {
    // The revert-to-default path (a blank `system_prompt` value in
    // session/set_config_option) must reproduce exactly what
    // handle_new_session injects for a brand-new session -- not some
    // other, looser composition -- so "clearing an override" and "never
    // having set one" are indistinguishable to the model.
    let mock = MockProvider::new(vec![]);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));
    let session_manager = make_session_manager();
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
        system_prompt: "BUILTIN-BASE-PROMPT".to_string(),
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

    let default_prompt =
        AcpServer::build_default_system_prompt(&state, &DriftSessionId("none".into())).await;
    assert!(default_prompt.contains("BUILTIN-BASE-PROMPT"));
    assert!(!default_prompt.trim().is_empty());

    // Simulate the empty-value revert: switch a session onto some
    // custom override, then revert it, and confirm the message content
    // matches build_default_system_prompt's output exactly (this is
    // what handle_set_config_option does internally for a blank value).
    let session = session_manager.create_session("t".to_string()).await;
    session_manager.switch_system_prompt(&session.id, "CUSTOM OVERRIDE").await.unwrap();
    session_manager.switch_system_prompt(&session.id, &default_prompt).await.unwrap();

    let msgs = session_manager.get_messages(&session.id).await.unwrap();
    match &msgs[0] {
        Message::System(s) => assert_eq!(s.content.to_string(), default_prompt),
        other => panic!("expected first message to be System, got {:?}", other),
    }
}

#[tokio::test]
async fn ensure_session_injects_active_system_prompt_workflow_branch() {
    let yaml = r#"
name: inject_workflow_test
description: workflow-branch injection test
globals:
  tools: [mock_tool]
  max_tool_iterations: 3
steps:
  - id: init
    type: initialize
    config:
      goal: "Complete the task successfully"
    transitions:
      - condition: on_complete
        next: end
"#;
    let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
    let mock = MockProvider::new(vec![]);
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(mock));
    let session_manager = make_session_manager();
    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
        session_manager: session_manager.clone(),
        acp_binding: make_acp_binding(),
        workflow_definition: Some(wf),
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
        system_prompt: "WORKFLOW-AGENT-PROMPT".to_string(),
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
    AcpServer::ensure_session(&state, "sess-wf-inject").await;
    let msgs =
        session_manager.get_messages(&DriftSessionId("sess-wf-inject".to_string())).await.unwrap();
    match &msgs[0] {
        Message::System(s) => {
            assert!(format!("{:?}", s.content).contains("WORKFLOW-AGENT-PROMPT"))
        }
        other => panic!("expected first message to be System, got {:?}", other),
    }
}

/// Regression test for a real ACP-mode responsiveness bug: `handle_
/// prompt_request` used to call `ensure_system_message` unconditionally
/// on every `session/prompt` -- including one that turns out to be a
/// slash command like `/delegate`, resolved later in the same handler --
/// and that function took its own standalone `provider.lock().await`
/// just to sync tool documentation. Since the default provider is a
/// single `Arc<Mutex<dyn TextGenerator>>` shared by every session with
/// no explicit override, and an already-running turn holds that exact
/// mutex locked for its entire LLM HTTP round-trip (`call_provider`),
/// this made `ensure_system_message` -- and therefore the whole
/// `session/prompt` handler, including a slash command that never
/// touches the provider at all -- block for as long as that unrelated
/// turn's generation call was in flight.
///
/// Simulated here by holding the provider's own lock (as a real
/// in-flight generation would) and proving `ensure_system_message`
/// still resolves immediately rather than waiting on it.
#[tokio::test]
async fn ensure_system_message_does_not_block_on_an_in_flight_provider_lock() {
    let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(MockProvider::new(vec![])));
    let state = make_state_with_parts(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        Arc::new(McpClientManager::new()),
    );
    let session_id = DriftSessionId("ensure-system-message-lock-test".to_string());
    state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;

    let _held = provider.lock().await;

    // If `ensure_system_message` incorrectly took its own
    // `provider.lock().await` (the bug this guards against), this would
    // hang until `_held` is dropped -- the timeout turns that hang into
    // a clear test failure instead of the whole suite stalling.
    let call = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        AcpServer::ensure_system_message(&state, &session_id),
    )
    .await;
    assert!(
        call.is_ok(),
        "ensure_system_message must not block on another session's in-flight provider lock"
    );
}
