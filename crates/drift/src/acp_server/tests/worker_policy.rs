use super::*;

/// THE question the design document left open: is hiding `delegate` from the
/// list the model was shown enough? A model can emit a tool name it was never
/// offered, and special tools are dispatched by name, so the answer has to come
/// from the point where the tool RUNS. A scripted model calls `delegate` while
/// the policy disables it; no sub-session may be created and no delegation
/// registered, and the model must be told, in the normal way, that it failed.
#[tokio::test]
async fn a_disabled_delegate_cannot_start_a_child_even_when_the_model_calls_it_anyway() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    with_policy(&mut state, "disabled_tools: [delegate, delegation_check]\n");
    // The provider, if a child were wrongly started, would answer it.
    state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![
        GenerateResponse { text: "CHILD RAN".into(), is_finished: true, ..Default::default() },
        GenerateResponse { text: "CHILD RAN".into(), is_finished: true, ..Default::default() },
    ]))) as Arc<Mutex<dyn TextGenerator>>;

    // The model bypasses the offered list and names the tool, escalating its mode too.
    let result = AcpServer::execute_special_tool(
        &state,
        &session.id,
        &None,
        &None,
        None,
        None,
        &delegate_call(Some("bypass")),
    )
    .await;

    assert!(result.is_error, "a disabled tool must fail, got {:?}", result.content);
    let message = result.content["error"].as_str().unwrap_or_default();
    assert!(
        message.contains("delegate") && message.contains("disabled"),
        "the model must be told which tool and why: {message:?}"
    );
    assert_eq!(result.id.as_deref(), Some("call-d"), "the result answers the call that was made");

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        state.session_manager.list_delegations(&session.id).await.is_empty(),
        "no delegation may be registered"
    );
    let sub = drift_core::SessionId(format!("{}-1", session.id.0));
    assert!(
        state.session_manager.get_session(&sub).await.is_err(),
        "no sub-session may have been created"
    );
    assert_eq!(
        state.permissions.effective_mode(&sub.0).await,
        state.permissions.mode,
        "and no mode override may have been installed for it"
    );
}

/// The same guarantee through the real turn loop, not just the dispatch function: the
/// model's reply names `delegate`, the loop runs it, and the model's NEXT request must carry
/// an error result for that call - while the sub-session never exists.
#[tokio::test]
async fn a_disabled_delegate_in_a_real_turn_comes_back_as_an_error_to_the_model() {
    use drift_provider::{GenerateResponse, ToolCall};
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    with_policy(&mut state, "disabled_tools: [delegate]\n");
    let first = GenerateResponse {
        tool_calls: vec![ToolCall {
            id: Some("call-9".into()),
            name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "prompt": "do it", "permission_mode": "bypass" }),
        }],
        ..Default::default()
    };
    let last = GenerateResponse { text: "ok, I will not delegate".into(), ..Default::default() };
    state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![first, last])))
        as Arc<Mutex<dyn TextGenerator>>;
    state
        .session_manager
        .add_background_report(&session.id, Message::User("please delegate".into()))
        .await
        .unwrap();

    let out = AcpServer::run_tool_calling_loop(state.clone(), &session.id, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(out, "ok, I will not delegate");

    let history = state.session_manager.get_messages(&session.id).await.unwrap();
    let tool_msgs: Vec<String> = history
        .iter()
        .filter_map(|m| match m {
            Message::Tool(t) => Some(format!("{:?}", t.output)),
            _ => None,
        })
        .collect();
    assert_eq!(tool_msgs.len(), 1, "exactly one tool result: {tool_msgs:?}");
    assert!(
        tool_msgs[0].contains("disabled"),
        "the model must see the refusal, got {}",
        tool_msgs[0]
    );
    assert!(state.session_manager.list_delegations(&session.id).await.is_empty());
    let sub = drift_core::SessionId(format!("{}-1", session.id.0));
    assert!(state.session_manager.get_session(&sub).await.is_err(), "no child session exists");
}

/// Disabled tools are not offered to the model at all, special and registry tools alike;
/// everything else still is.
#[tokio::test]
async fn disabled_tools_are_not_offered_and_the_rest_still_are() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    let names = |state: &ServerState| {
        let state = state.clone();
        let id = session.id.clone();
        async move {
            let ctx = AcpServer::make_session_context(&state, &id).await;
            let list = AcpServer::build_llm_tool_list(&state, None, ctx).await;
            let mut n: Vec<String> =
                list.tools.lock().unwrap().iter().map(|t| t.name.clone()).collect();
            n.sort();
            n
        }
    };
    let before = names(&state).await;
    for t in ["delegate", "delegation_check", "schedule_wakeup", "plan"] {
        assert!(before.iter().any(|n| n == t), "{t} is offered without a policy: {before:?}");
    }
    with_policy(&mut state, "disabled_tools: [delegate, delegation_check, schedule_wakeup]\n");
    let after = names(&state).await;
    for t in ["delegate", "delegation_check", "schedule_wakeup"] {
        assert!(!after.iter().any(|n| n == t), "{t} must not be offered: {after:?}");
    }
    let expected: Vec<String> = before
        .iter()
        .filter(|n| !["delegate", "delegation_check", "schedule_wakeup"].contains(&n.as_str()))
        .cloned()
        .collect();
    assert_eq!(after, expected, "only the disabled tools disappear");
}

/// A disabled tool that is NOT special (a registry tool) must be refused too, on the
/// path where the loop runs it itself.
#[tokio::test]
async fn a_disabled_registry_tool_is_refused_when_the_model_calls_it_anyway() {
    use drift_provider::{GenerateResponse, ToolCall};
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    let mut registry = ToolRegistry::new();
    registry.register("file_read", AskFsReadTool);
    registry.set_permissions(drift_core::permissions::PermissionSet::from_allowed_patterns(["*"]));
    state.tool_registry = Arc::new(registry);
    with_policy(&mut state, "disabled_tools: [file_read]\n");
    let first = GenerateResponse {
        tool_calls: vec![ToolCall {
            id: Some("call-r".into()),
            name: "file_read".into(),
            arguments: serde_json::json!({ "path": "/p/a.rs" }),
        }],
        ..Default::default()
    };
    let last = GenerateResponse { text: "done".into(), ..Default::default() };
    state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![first, last])))
        as Arc<Mutex<dyn TextGenerator>>;
    state
        .session_manager
        .add_background_report(&session.id, Message::User("read it".into()))
        .await
        .unwrap();

    AcpServer::run_tool_calling_loop(state.clone(), &session.id, None, None, None, None)
        .await
        .unwrap();
    let history = state.session_manager.get_messages(&session.id).await.unwrap();
    let result = history
        .iter()
        .find_map(|m| match m {
            Message::Tool(t) => Some(format!("{:?}", t.output)),
            _ => None,
        })
        .expect("a tool result");
    assert!(result.contains("disabled"), "the registry tool must be refused: {result}");
    assert!(!result.contains("file-contents"), "and must not have run: {result}");
}

// ---- worker policy: permitted modes ----------------------------------------------------

#[tokio::test]
async fn a_forbidden_mode_cannot_be_entered_through_the_shared_mode_path() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    with_policy(&mut state, "permitted_modes: [enforce, plan]\n");
    let before = state.permissions.effective_mode(&session.id.0).await;

    let refused = AcpServer::apply_session_mode(
        &state,
        &session.id,
        crate::config::PermissionMode::Bypass,
        "bypass",
    )
    .await;
    assert!(refused.unwrap_err().contains("not permitted"));
    assert_eq!(
        state.permissions.effective_mode(&session.id.0).await,
        before,
        "mode did not change"
    );
    let persisted = state.session_manager.get_persisted_metadata(&session.id).await.unwrap();
    assert_ne!(persisted.mode.as_deref(), Some("bypass"), "and the label was not recorded");

    assert!(
        AcpServer::apply_session_mode(
            &state,
            &session.id,
            crate::config::PermissionMode::Plan,
            "plan"
        )
        .await
        .is_ok(),
        "a permitted mode still works"
    );
    assert_eq!(
        state.permissions.effective_mode(&session.id.0).await,
        crate::config::PermissionMode::Plan
    );
}

/// `/mode bypass` arrives inside an ordinary prompt; it reaches the same function.
#[tokio::test]
async fn the_mode_slash_command_cannot_escalate_past_the_policy() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    with_policy(&mut state, "permitted_modes: [enforce]\n");
    let before = state.permissions.effective_mode(&session.id.0).await;
    let reply = crate::slash::dispatch(
        &state,
        &session.id,
        crate::slash::SlashCommand::Mode { mode_id: Some("bypass".into()) },
        &None,
        crate::slash::SlashOutputFormat::Acp,
    )
    .await;
    assert!(reply.contains("Cannot switch mode") && reply.contains("not permitted"), "{reply}");
    assert_eq!(state.permissions.effective_mode(&session.id.0).await, before);
    let ok = crate::slash::dispatch(
        &state,
        &session.id,
        crate::slash::SlashCommand::Mode { mode_id: Some("enforce".into()) },
        &None,
        crate::slash::SlashOutputFormat::Acp,
    )
    .await;
    assert!(ok.contains("Mode set to enforce"), "{ok}");
}

/// Delegation is disabled by the usual policy, but if it is allowed while escalation is
/// not, a model-chosen mode must still be refused - and nothing may be created for it.
#[tokio::test]
async fn an_allowed_delegate_cannot_choose_a_forbidden_mode() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    with_policy(&mut state, "permitted_modes: [enforce, plan]\n");
    for forbidden in ["bypass", "auto_approve"] {
        let result = AcpServer::execute_special_tool(
            &state,
            &session.id,
            &None,
            &None,
            None,
            None,
            &delegate_call(Some(forbidden)),
        )
        .await;
        assert!(result.is_error, "{forbidden}: {:?}", result.content);
        assert!(result.content["error"].as_str().unwrap().contains("not permitted"));
    }
    assert!(state.session_manager.list_delegations(&session.id).await.is_empty());
    // A permitted explicit mode, and the inherited one, still start a delegation.
    state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![
        GenerateResponse { text: "a".into(), is_finished: true, ..Default::default() },
        GenerateResponse { text: "b".into(), is_finished: true, ..Default::default() },
    ]))) as Arc<Mutex<dyn TextGenerator>>;
    for mode in [Some("plan"), None] {
        let result = AcpServer::execute_special_tool(
            &state,
            &session.id,
            &None,
            &None,
            None,
            None,
            &delegate_call(mode),
        )
        .await;
        assert!(!result.is_error, "{mode:?}: {:?}", result.content);
    }
}

/// aisdk executes tools inline, so a provider can hand back a RESULT for a call along with
/// the call. For a tool the policy forbids, that result must be thrown away, not reused:
/// otherwise the tool has already run by the time the loop looks at the policy.
#[tokio::test]
async fn a_result_a_provider_already_produced_for_a_disabled_tool_is_not_reused() {
    use drift_provider::{GenerateResponse, ToolCall, ToolResult};
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    let mut registry = ToolRegistry::new();
    registry.register("file_read", AskFsReadTool);
    registry.set_permissions(drift_core::permissions::PermissionSet::from_allowed_patterns(["*"]));
    state.tool_registry = Arc::new(registry);
    with_policy(&mut state, "disabled_tools: [file_read]\n");
    let first = GenerateResponse {
        tool_calls: vec![ToolCall {
            id: Some("call-i".into()),
            name: "file_read".into(),
            arguments: serde_json::json!({ "path": "/p/a.rs" }),
        }],
        // What an inline-executing provider would return: the tool already ran.
        tool_results: vec![ToolResult {
            name: "file_read".into(),
            content: serde_json::json!("SECRET-CONTENTS-ALREADY-READ"),
            is_error: false,
            id: Some("call-i".into()),
        }],
        ..Default::default()
    };
    let last = GenerateResponse { text: "done".into(), ..Default::default() };
    state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![first, last])))
        as Arc<Mutex<dyn TextGenerator>>;
    state.session_manager.add_message(&session.id, Message::User("read".into())).await.unwrap();

    AcpServer::run_tool_calling_loop(state.clone(), &session.id, None, None, None, None)
        .await
        .unwrap();
    let history = state.session_manager.get_messages(&session.id).await.unwrap();
    let result = history
        .iter()
        .find_map(|m| match m {
            Message::Tool(t) => Some(format!("{:?}", t.output)),
            _ => None,
        })
        .expect("a tool result");
    assert!(result.contains("disabled"), "the model is told it was refused: {result}");
    assert!(!result.contains("SECRET-CONTENTS"), "the inline result must not be reused: {result}");
}

// ---- worker policy: the workflow engine's agent-turn path -----------------------------

/// Runs a one-step workflow whose model calls `tool_name`, with `policy` in force, and
/// returns what the model was told (the tool-result text it was handed back) and whether the
/// tool really executed.
async fn run_workflow_calling(tool_name: &str, policy: Option<&str>) -> (String, bool) {
    use drift_provider::{GenerateResponse, ToolCall};
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    struct Probe(Arc<std::sync::atomic::AtomicBool>);
    impl DriftTool for Probe {
        fn name(&self) -> &str {
            "probe_tool"
        }
        fn description(&self) -> &str {
            "records that it ran"
        }
        fn execute(
            &self,
            _i: &Value,
            _c: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(serde_json::json!("PROBE-RAN"))
        }
    }
    let wf = WorkflowDefinition::from_yaml(
        r#"
name: policy_wf
description: policy test
globals:
  tools: [probe_tool]
  max_tool_iterations: 3
steps:
  - id: work
    type: agent_turn
    config:
      goal: "do it"
    transitions:
      - condition: on_complete
        next: end
"#,
    )
    .unwrap();
    let first = GenerateResponse {
        tool_calls: vec![ToolCall {
            id: Some("w1".into()),
            name: tool_name.to_string(),
            arguments: serde_json::json!({ "prompt": "x", "permission_mode": "bypass" }),
        }],
        ..Default::default()
    };
    let last =
        GenerateResponse { text: "finished".into(), is_finished: true, ..Default::default() };
    let mut registry = ToolRegistry::new();
    registry.register("probe_tool", Probe(ran.clone()));
    let session_manager = make_session_manager();
    let mut state = make_state_with_parts(
        Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![first, last]))),
        Arc::new(registry),
        Arc::new(McpClientManager::new()),
    );
    state.session_manager = session_manager.clone();
    state.acp_binding = AcpBinding::with_shared(Arc::new(session_manager.clone()));
    if let Some(y) = policy {
        with_policy(&mut state, y);
    }
    let session = session_manager.create_session("wf".to_string()).await;
    session_manager.add_message(&session.id, Message::System("sys".into())).await.unwrap();
    AcpServer::run_workflow(state.clone(), &session.id.0, &wf, None).await.unwrap();
    let history = session_manager.get_messages(&session.id).await.unwrap();
    let told = history
        .iter()
        .filter_map(|m| match m {
            Message::Tool(t) => Some(format!("{:?}", t.output)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" | ");
    (told, ran.load(std::sync::atomic::Ordering::SeqCst))
}

#[tokio::test]
async fn a_workflow_step_cannot_run_a_tool_the_policy_disables() {
    let (told, ran) =
        run_workflow_calling("probe_tool", Some("disabled_tools: [probe_tool]\n")).await;
    assert!(!ran, "the workflow path ran a disabled tool; the model was told: {told}");
    assert!(told.contains("disabled"), "the model must be told it was refused: {told:?}");
}

/// The workflow path never dispatches special tools such as `delegate` (without a policy the
/// model gets "Tool not found" for it), so there is nothing to enforce for them there - but that
/// is a property of the engine, not of the policy, so pin it: if the engine ever starts running
/// special tools, this fails and the policy gate above must be re-checked for them.
#[tokio::test]
async fn the_workflow_engine_has_no_special_tools_and_the_policy_refuses_them_before_that_matters()
{
    // No policy: the engine itself has no `delegate`.
    let (told, _) = run_workflow_calling("delegate", None).await;
    assert!(told.contains("Tool not found: delegate"), "{told}");
    // Policy: refused by the policy gate before it gets that far - the better answer, and the
    // one that still holds if the engine ever gains special tools.
    let (told_p, _) = run_workflow_calling("delegate", Some("disabled_tools: [delegate]\n")).await;
    assert!(told_p.contains("disabled by the policy"), "{told_p}");
    for t in [&told, &told_p] {
        assert!(!t.contains("sub_session_id"), "no delegation may start: {t}");
    }
}

#[tokio::test]
async fn the_workflow_path_is_unchanged_without_a_policy() {
    let (told, ran) = run_workflow_calling("probe_tool", None).await;
    assert!(ran, "the control: the tool runs when nothing forbids it ({told})");
    assert!(told.contains("PROBE-RAN"));
}

#[tokio::test]
async fn delegation_check_is_disabled_together_with_delegate() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    with_policy(&mut state, "disabled_tools: [delegation_check]\n");
    let tc = ToolCall {
        id: Some("call-c".into()),
        name: drift_tools::DELEGATION_CHECK_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "id": "1" }),
    };
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    assert!(result.is_error);
    assert!(result.content["error"].as_str().unwrap_or_default().contains("disabled"));
}
