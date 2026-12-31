use super::*;

// ========================================================================
// delegate special-tool tests
// ========================================================================

#[tokio::test]
async fn delegate_starts_a_background_delegation_and_persists_the_sub_session() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    // Swap in a provider whose single response ends the sub-session's
    // turn immediately (no tool calls), so the background loop
    // completes deterministically without any real network access.
    state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![GenerateResponse {
        text: "done".to_string(),
        is_finished: true,
        ..Default::default()
    }]))) as Arc<Mutex<dyn TextGenerator>>;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "prompt": "summarize the repo" }),
    };

    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;

    assert!(!result.is_error, "delegate must succeed: {:?}", result.content);
    let deleg_id = result.content["delegation_id"].as_str().unwrap().to_string();
    let sub_session_id = result.content["sub_session_id"].as_str().unwrap().to_string();
    // The delegation id is a short, bare number -- easy to type as
    // `/delegate 1 ...` -- not a "deleg-N" prefix.
    assert_eq!(deleg_id, "1");
    // The sub-session id is derived from the parent session id and the
    // delegation id (not a random UUID) so the friendly `/delegate <id>`
    // handle and the actual persisted session id are consistent with
    // each other.
    assert_eq!(sub_session_id, format!("{}-{deleg_id}", session.id.0));

    // The sub-session must have the RateLimited nudge auto-configured
    // so an HTTP 429 during its own background loop retries with
    // backoff instead of immediately failing the whole delegation --
    // a delegation otherwise has no rate-limit resilience at all,
    // unlike a top-level turn where this is an explicit user opt-in.
    let sub_id = drift_core::SessionId(sub_session_id.clone());
    let nudge =
        state.session_manager.get_nudge(&sub_id, drift_core::NudgeCondition::RateLimited).await;
    assert!(nudge.is_some(), "delegation sub-session must have a RateLimited nudge configured");

    // Give the spawned background task a moment to run to completion.
    for _ in 0..50 {
        let delegations = state.session_manager.list_delegations(&session.id).await;
        if delegations.iter().any(|d| d.status != drift_core::BackgroundTaskStatus::Running) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let delegations = state.session_manager.list_delegations(&session.id).await;
    assert_eq!(delegations.len(), 1);
    assert_eq!(delegations[0].id, deleg_id);
    assert_eq!(delegations[0].status, drift_core::BackgroundTaskStatus::Completed);
    // `result_summary` must carry the delegation's ACTUAL final answer,
    // not a generic placeholder like "delegate [1] finished." -- it is
    // the durable record of what a delegation produced, read by e.g.
    // the `delegation_check` tool's own `summary` field.
    let summary = delegations[0].result_summary.as_deref().unwrap();
    assert!(
        summary.contains("done"),
        "result_summary must carry the delegation's real final text, not a placeholder: \
             {summary}"
    );

    // The sub-session's own prompt was actually seeded and its
    // persisted directory lives NESTED UNDER ITS OWN PARENT SESSION's
    // directory -- not flat under the project alongside every other
    // session.
    let sub_messages = state
        .session_manager
        .get_messages(&drift_core::SessionId(sub_session_id.clone()))
        .await
        .unwrap();
    assert!(!sub_messages.is_empty());
    let expected_dir = dir
        .path()
        .join("sessions")
        .join("session-info-update-test")
        .join(&session.id.0)
        .join("delegations")
        .join(&sub_session_id);
    assert!(
        expected_dir.join("metadata.json").exists(),
        "delegation must be nested under its parent session's own directory: {expected_dir:?}"
    );

    // A delegation's sub-session must be seeded with a system message
    // before its user prompt -- omitting it entirely causes the
    // Anthropic native (OAuth bearer) client to send a request with no
    // system block at all, which that provider's backend rejects
    // (observed as a generic HTTP 429 rate_limit_error easily
    // mistaken for real rate limiting, rather than any concurrency or
    // rate-limit issue).
    assert!(
        matches!(sub_messages.first(), Some(aisdk::core::messages::Message::System(_))),
        "delegation sub-session's first message must be a system message, got: {:?}",
        sub_messages.first()
    );
    assert!(
        matches!(sub_messages.get(1), Some(aisdk::core::messages::Message::User(_))),
        "delegation sub-session's second message must be the seeded user prompt, got: {:?}",
        sub_messages.get(1)
    );

    // The delegation's own conclusion must be fed back into the
    // *parent* session's own history automatically -- without this, the
    // parent session has no way to learn a delegation ever finished
    // except by a human/model explicitly polling it.
    let parent_messages = state.session_manager.get_messages(&session.id).await.unwrap();
    let found_summary = parent_messages.iter().any(|m| match m {
        aisdk::core::messages::Message::User(u) => {
            u.content.contains(&deleg_id) && u.content.contains("done")
        }
        _ => false,
    });
    assert!(
        found_summary,
        "parent session history must contain the delegation's REAL completion summary \
             (not a generic placeholder): {parent_messages:?}"
    );
}

/// Once a delegation completes and its report is silently appended to
/// the parent session's history, a follow-up turn must actually run on
/// the parent session so the model sees and acts on that report --
/// rather than the report only ever surfacing whenever a human happens
/// to prompt the parent session again. Verified by giving the shared
/// `MockProvider` TWO queued responses: one for the delegation
/// sub-session's own turn, and a second, distinctly-texted one that can
/// only have been consumed by a follow-up turn on the PARENT session.
#[tokio::test]
async fn delegate_completion_launches_a_followup_turn_on_the_parent_session() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![
        GenerateResponse {
            text: "sub-session done".to_string(),
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "parent followup response".to_string(),
            is_finished: true,
            ..Default::default()
        },
    ]))) as Arc<Mutex<dyn TextGenerator>>;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "prompt": "summarize the repo" }),
    };
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    assert!(!result.is_error, "delegate must succeed: {:?}", result.content);

    // Wait for the delegation AND its follow-up turn to both complete:
    // the parent session's history gains a second Assistant message
    // once the follow-up turn's own response is recorded.
    let mut saw_followup = false;
    for _ in 0..100 {
        let parent_messages = state.session_manager.get_messages(&session.id).await.unwrap();
        if parent_messages.iter().any(|m| match m {
            aisdk::core::messages::Message::Assistant(a) => {
                matches!(
                    &a.content,
                    aisdk::core::language_model::LanguageModelResponseContentType::Text(t)
                        if t == "parent followup response"
                )
            }
            _ => false,
        }) {
            saw_followup = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_followup,
        "a follow-up turn must run on the parent session and record its own response \
             after the delegation's report was appended"
    );
}

/// The actual bug this fixes: a delegation created from a session
/// already running in a permissive mode (`bypass` here) must inherit
/// that mode for its own sub-session, rather than always falling back
/// to the server's own configured default (`enforce` in
/// `make_state_with_persisted_session`). Before this fix, every
/// delegation's sub-session silently ran in `enforce` regardless of the
/// parent's actual mode, denying tool calls the parent session would
/// have allowed.
#[tokio::test]
async fn delegate_inherits_the_parent_sessions_effective_permission_mode() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;
    state.permissions.set_mode_override(&session.id.0, crate::config::PermissionMode::Bypass).await;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "prompt": "summarize the repo" }),
    };
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    assert!(!result.is_error, "delegate must succeed: {:?}", result.content);
    let sub_session_id = result.content["sub_session_id"].as_str().unwrap().to_string();

    assert_eq!(
        state.permissions.effective_mode(&sub_session_id).await,
        crate::config::PermissionMode::Bypass,
        "the delegation's sub-session must inherit the parent's bypass mode"
    );
}

/// An explicit `permission_mode` argument on the `delegate` call must
/// win over the parent session's own mode.
#[tokio::test]
async fn delegate_honors_an_explicit_permission_mode_override() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;
    // Parent stays at the default `enforce`; the delegate call
    // explicitly requests `bypass` for just this sub-session.

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
        arguments: serde_json::json!({
            "prompt": "summarize the repo",
            "permission_mode": "bypass",
        }),
    };
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    assert!(!result.is_error, "delegate must succeed: {:?}", result.content);
    let sub_session_id = result.content["sub_session_id"].as_str().unwrap().to_string();

    assert_eq!(
        state.permissions.effective_mode(&sub_session_id).await,
        crate::config::PermissionMode::Bypass,
        "an explicit permission_mode argument must override the parent's own mode"
    );
}

/// `ask` has no live client to prompt inside a delegation's background
/// loop, so it must be downgraded to `auto_approve` rather than
/// silently denying every permission gap outright.
#[tokio::test]
async fn delegate_downgrades_an_inherited_or_requested_ask_mode_to_auto_approve() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;
    state.permissions.set_mode_override(&session.id.0, crate::config::PermissionMode::Ask).await;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "prompt": "summarize the repo" }),
    };
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    assert!(!result.is_error, "delegate must succeed: {:?}", result.content);
    let sub_session_id = result.content["sub_session_id"].as_str().unwrap().to_string();

    assert_eq!(
        state.permissions.effective_mode(&sub_session_id).await,
        crate::config::PermissionMode::AutoApprove,
        "an inherited ask mode must be downgraded to auto_approve for a delegation"
    );
}

/// An unknown `permission_mode` value must be rejected up front (before
/// ever creating the sub-session), matching `session/set_mode`'s own
/// unknown-id handling.
#[tokio::test]
async fn delegate_rejects_an_unknown_permission_mode() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
        arguments: serde_json::json!({
            "prompt": "summarize the repo",
            "permission_mode": "not-a-real-mode",
        }),
    };
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    assert!(result.is_error, "an unknown permission_mode must be rejected");
    assert!(result.content.to_string().contains("not-a-real-mode"), "got: {:?}", result.content);
}

/// The control: with no policy, or a policy that does not name `delegate`, the same
/// call still works, so the check above is not passing because delegate is broken.
#[tokio::test]
async fn without_a_policy_or_with_another_tool_disabled_delegate_still_runs() {
    for yaml in [None, Some("disabled_tools: [web_crawl]\n"), Some("{}\n")] {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        state.provider =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![GenerateResponse {
                text: "done".into(),
                is_finished: true,
                ..Default::default()
            }]))) as Arc<Mutex<dyn TextGenerator>>;
        if let Some(y) = yaml {
            with_policy(&mut state, y);
        }
        let result = AcpServer::execute_special_tool(
            &state,
            &session.id,
            &None,
            &None,
            None,
            None,
            &delegate_call(None),
        )
        .await;
        assert!(
            !result.is_error,
            "policy {yaml:?}: delegate must still work: {:?}",
            result.content
        );
    }
}

#[tokio::test]
async fn delegate_requires_a_non_empty_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "prompt": "   " }),
    };

    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;

    assert!(result.is_error, "an empty prompt must be a structured error");
    assert!(state.session_manager.list_delegations(&session.id).await.is_empty());
}

#[tokio::test]
async fn delegate_with_unknown_provider_name_errors_without_starting_anything() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
        arguments: serde_json::json!({
            "prompt": "do something",
            "provider": "totally-not-configured-anywhere",
        }),
    };

    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;

    // `build_provider_config_for_named_provider` never fails purely on an
    // unrecognized *name* (it falls back to treating the name itself as
    // the provider type, exactly like process startup's own
    // `resolve_provider`) -- constructing an actual `DriftProvider` for
    // that fabricated type is what fails, since it has no known wire
    // format. Either way this must surface as a structured tool error,
    // not start a delegation.
    assert!(result.is_error, "an unresolvable provider must be a structured error");
    assert!(state.session_manager.list_delegations(&session.id).await.is_empty());
}

/// The actual bug this fixes: a delegation whose `provider` argument
/// resolves to a DeepSeek-shaped provider type must use THAT
/// provider's own `requires_reasoning_content` requirement (true, by
/// `default_requires_reasoning_content`) for its own sub-session, even
/// though the server's own startup default (from `MockProvider`/the
/// test harness) is false. Before this fix, `SessionProviderOverride`
/// carried no such field at all, so a delegation's sub-session always
/// used the server's startup value regardless of which provider the
/// delegation itself actually used -- corrupting that session's
/// replayed history and failing later requests with an HTTP 400 (the
/// real-world report this fix addresses: a server whose main provider
/// did NOT require the field, delegating to one that did).
#[tokio::test]
async fn delegate_sub_session_uses_its_own_providers_requires_reasoning_content() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    assert!(
        !state.requires_reasoning_content_field,
        "sanity check: the server's own startup default must be false for this test to \
             mean anything"
    );
    // A named "deepseek" provider with a real (fake, but present)
    // api_key so `DriftProvider::new` can actually construct it --
    // `default_requires_reasoning_content` keys off the provider TYPE
    // (here also "deepseek", since `type` defaults to the provider key
    // name), not anything explicitly set on this entry.
    let config: crate::config::DriftConfig =
        serde_yaml::from_str("providers:\n  deepseek:\n    api_key: sk-test-fake\n").unwrap();
    state.config = std::sync::Arc::new(config);

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
        arguments: serde_json::json!({
            "prompt": "summarize the repo",
            "provider": "deepseek",
        }),
    };
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    assert!(!result.is_error, "delegate must succeed: {:?}", result.content);
    let sub_session_id = result.content["sub_session_id"].as_str().unwrap().to_string();
    let sub_id = DriftSessionId(sub_session_id);

    assert!(
        AcpServer::effective_requires_reasoning_content(&state, &sub_id).await,
        "the delegation's sub-session must use its own deepseek provider's \
             requires_reasoning_content (true), not the server's startup default (false)"
    );
}

#[test]
fn delegation_stagger_delay_increases_by_ordinal_and_caps() {
    assert_eq!(AcpServer::delegation_stagger_delay("1"), Duration::from_millis(0));
    assert_eq!(AcpServer::delegation_stagger_delay("2"), Duration::from_millis(300));
    assert_eq!(AcpServer::delegation_stagger_delay("3"), Duration::from_millis(600));
    // Capped at 2s regardless of how large the ordinal grows.
    assert_eq!(AcpServer::delegation_stagger_delay("100"), Duration::from_millis(2000));
}

#[test]
fn delegation_stagger_delay_falls_back_to_zero_for_a_malformed_id() {
    assert_eq!(AcpServer::delegation_stagger_delay("not-a-number"), Duration::from_millis(0));
    assert_eq!(AcpServer::delegation_stagger_delay(""), Duration::from_millis(0));
}

// ========================================================================
// delegation_check special-tool tests
// ========================================================================

#[tokio::test]
async fn delegation_check_reports_status_and_queued_output_without_sending_anything() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;
    let allocated_id = state.session_manager.allocate_delegation_id(&session.id).await;
    let (deleg_id, _token, mut mailbox_rx, queue) = state
        .session_manager
        .register_delegation(
            &session.id,
            allocated_id,
            drift_core::SessionId("deleg-sub-1".to_string()),
            "summarize the repo".to_string(),
            None,
        )
        .await;
    drift_core::delegation::push_to_delegation_queue(&queue, "line one".to_string()).await;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATION_CHECK_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "id": deleg_id }),
    };
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;

    assert!(!result.is_error, "delegation_check must succeed: {:?}", result.content);
    assert_eq!(result.content["id"], deleg_id);
    assert_eq!(result.content["sub_session_id"], "deleg-sub-1");
    assert_eq!(result.content["status"], "running");
    assert_eq!(result.content["queued_output"], serde_json::json!(["line one"]));
    assert!(result.content["message_sent"].is_null());

    // No message was given, so nothing must have been forwarded.
    assert!(mailbox_rx.try_recv().is_err());
}

#[tokio::test]
async fn delegation_check_with_message_forwards_into_the_mailbox() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;
    let allocated_id = state.session_manager.allocate_delegation_id(&session.id).await;
    let (deleg_id, _token, mut mailbox_rx, _queue) = state
        .session_manager
        .register_delegation(
            &session.id,
            allocated_id,
            drift_core::SessionId("deleg-sub-1".to_string()),
            "task".to_string(),
            None,
        )
        .await;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATION_CHECK_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "id": deleg_id, "message": "please also check tests" }),
    };
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;

    assert!(!result.is_error, "delegation_check must succeed: {:?}", result.content);
    assert_eq!(result.content["message_sent"], serde_json::json!(true));
    assert!(result.content["message_error"].is_null());

    let forwarded = mailbox_rx.try_recv().expect("message must be forwarded");
    match forwarded {
        aisdk::core::messages::Message::User(u) => {
            assert_eq!(u.content, "please also check tests");
        }
        other => panic!("expected a User message, got {other:?}"),
    }
}

#[tokio::test]
async fn delegation_check_sending_to_a_finished_delegation_reports_the_failure() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;
    let allocated_id = state.session_manager.allocate_delegation_id(&session.id).await;
    let (deleg_id, _token, mailbox_rx, _queue) = state
        .session_manager
        .register_delegation(
            &session.id,
            allocated_id,
            drift_core::SessionId("deleg-sub-1".to_string()),
            "task".to_string(),
            None,
        )
        .await;
    // Simulate the delegation's background loop having already exited:
    // dropping the receiver closes the channel from the send side's
    // perspective.
    drop(mailbox_rx);
    state
        .session_manager
        .complete_delegation(
            &session.id,
            &deleg_id,
            drift_core::BackgroundTaskStatus::Completed,
            Some("done".to_string()),
        )
        .await;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATION_CHECK_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "id": deleg_id, "message": "keep going" }),
    };
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;

    assert!(!result.is_error, "checking a finished delegation is not itself an error");
    assert_eq!(result.content["status"], "completed");
    assert_eq!(result.content["message_sent"], serde_json::json!(false));
    assert!(
        result.content["message_error"].as_str().is_some(),
        "must explain why the message was not delivered: {:?}",
        result.content
    );
}

#[tokio::test]
async fn delegation_check_requires_a_non_empty_id() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATION_CHECK_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "id": "" }),
    };
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    assert!(result.is_error, "an empty id must be a structured error");
}

#[tokio::test]
async fn delegation_check_unknown_id_is_a_structured_error() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATION_CHECK_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "id": "deleg-does-not-exist" }),
    };
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    assert!(result.is_error, "an unknown delegation id must be a structured error");
}

/// A session that was switched to another model hands that model on. It used to fall back to the
/// server's default, while the tool said that it was inherited.
#[tokio::test]
async fn delegate_inherits_the_sessions_own_provider() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;
    let start = || drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "prompt": "summarize the repo" }),
    };
    let run = |tc: drift_provider::ToolCall| {
        let (state, id) = (state.clone(), session.id.clone());
        async move {
            let result =
                AcpServer::execute_special_tool(&state, &id, &None, &None, None, None, &tc).await;
            assert!(!result.is_error, "{:?}", result.content);
            result.content["sub_session_id"].as_str().unwrap().to_string()
        }
    };
    let plain = run(start()).await;
    assert!(!state.provider_overrides.lock().await.contains_key(&plain), "the server's default");

    let own = Arc::new(Mutex::new(MockProvider::new(vec![text_only_response("done")])))
        as Arc<Mutex<dyn TextGenerator>>;
    state.provider_overrides.lock().await.insert(
        session.id.0.clone(),
        SessionProviderOverride {
            config: Arc::new(drift_provider::DriftProviderConfig::new("openai", "big")),
            max_generations_per_turn: Some(7),
            provider: own.clone(),
            model: "big".to_string(),
            api_key_suffix: None,
            requires_reasoning_content: false,
        },
    );
    let sub = DriftSessionId(run(start()).await);
    assert!(Arc::ptr_eq(&AcpServer::effective_provider(&state, &sub).await, &own));
    assert_eq!(state.provider_overrides.lock().await[&sub.0].model, "big");
}

#[test]
fn delegate_names_the_providers_that_have_a_purpose() {
    let config = |yaml: &str| serde_yaml::from_str::<crate::config::DriftConfig>(yaml).unwrap();
    let plain = AcpServer::delegate_description(&config("providers: {a: {model: m}}"));
    assert_eq!(plain, drift_tools::delegate_tool_description());
    let listed = AcpServer::delegate_description(&config(
        "providers: {a: {model: m}, opus: {model: claude-opus, use_for: security review}}",
    ));
    assert!(
        listed.starts_with(&plain) && listed.ends_with("\n- opus (claude-opus): security review")
    );
}
