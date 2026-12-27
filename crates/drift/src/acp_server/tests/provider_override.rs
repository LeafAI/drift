use super::*;

// ========================================================================
// _cc.leafai/provider/set Tests
// ========================================================================

fn provider_set_request(params: serde_json::Value) -> agent_client_protocol::UntypedMessage {
    agent_client_protocol::UntypedMessage::new(crate::provider_set::PROVIDER_SET_METHOD, params)
        .expect("serialize _cc.leafai/provider/set params")
}

#[tokio::test]
async fn provider_set_switches_provider_and_reports_ok() {
    let state = make_timeout_server_state();
    let request = provider_set_request(serde_json::json!({
        "sessionId": "s1",
        "providerType": "deepseek",
        "model": "deepseek-chat",
        "apiKey": "sk-test",
    }));
    let result = crate::provider_set::handle_request(&state, request)
        .await
        .expect("_cc.leafai/provider/set must succeed");
    assert_eq!(result["ok"], serde_json::json!(true));
    assert_eq!(result["sessionId"], serde_json::json!("s1"));
    assert_eq!(result["providerType"], serde_json::json!("deepseek"));
    assert_eq!(result["model"], serde_json::json!("deepseek-chat"));
}

/// Regression test: `_cc.leafai/provider/set` must install an override reachable
/// via `AcpServer::effective_provider`/`build_session_metadata_meta`
/// for *exactly* the requested session, and must leave a second,
/// unrelated session completely untouched (no override at all, still
/// reporting the server's startup default) -- otherwise `/metadata`
/// and `initialize`'s `_meta.model` would either report stale values
/// or leak one session's switch onto another's.
#[tokio::test]
async fn provider_set_installs_a_session_scoped_override_only() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session_a) = make_state_with_persisted_session(dir.path()).await;
    let session_b = state.session_manager.create_session("Session B".to_string()).await;
    *state.model.write().await = "startup-default-model".to_string();

    let request = provider_set_request(serde_json::json!({
        "sessionId": session_a.id.0,
        "providerType": "deepseek",
        "model": "deepseek-v4-flash",
        "apiKey": "sk-test-9f2c",
    }));
    crate::provider_set::handle_request(&state, request)
        .await
        .expect("_cc.leafai/provider/set must succeed");

    let meta_a = AcpServer::build_session_metadata_meta(&state, &session_a.id.0).await;
    assert_eq!(meta_a["model"], serde_json::json!("deepseek-v4-flash"));
    assert_eq!(meta_a["apiKeySuffix"], serde_json::json!("9f2c"));

    let meta_b = AcpServer::build_session_metadata_meta(&state, &session_b.id.0).await;
    assert_eq!(
        meta_b["model"],
        serde_json::json!("startup-default-model"),
        "an unrelated session must keep reporting the server's startup default, \
             not session A's override"
    );
    assert_eq!(meta_b["apiKeySuffix"], serde_json::Value::Null);
}

/// End-to-end regression test (beyond just the metadata bookkeeping
/// above): a session with a `_cc.leafai/provider/set` override installed must
/// actually *generate* through that override's provider, and a session
/// with none must keep generating through the server's startup
/// default -- proven by giving each provider a distinguishable canned
/// response and running a real turn on both sessions.
#[tokio::test]
async fn effective_provider_is_used_for_generation_not_just_reported_in_metadata() {
    let default_provider = MockProvider::new(vec![text_only_response("FROM_DEFAULT")]);
    let state = make_state_with_parts(
        Arc::new(Mutex::new(default_provider)) as Arc<Mutex<dyn TextGenerator>>,
        Arc::new(ToolRegistry::new()),
        Arc::new(McpClientManager::new()),
    );

    let session_with_override = session_with_user_message(&state, "has-override").await;
    let session_without_override = session_with_user_message(&state, "no-override").await;

    let override_provider = MockProvider::new(vec![text_only_response("FROM_OVERRIDE")]);
    state.provider_overrides.lock().await.insert(
        session_with_override.0.clone(),
        SessionProviderOverride {
            config: std::sync::Arc::new(drift_provider::DriftProviderConfig::new("openai", "m")),
            max_generations_per_turn: None,
            provider: Arc::new(Mutex::new(override_provider)) as Arc<Mutex<dyn TextGenerator>>,
            model: "overridden-model".to_string(),
            api_key_suffix: None,
            requires_reasoning_content: false,
        },
    );

    let overridden_result = AcpServer::run_tool_calling_loop(
        state.clone(),
        &session_with_override,
        None,
        None,
        None,
        None,
    )
    .await
    .expect("turn on the overridden session must succeed");
    assert_eq!(overridden_result, "FROM_OVERRIDE");

    let default_result = AcpServer::run_tool_calling_loop(
        state.clone(),
        &session_without_override,
        None,
        None,
        None,
        None,
    )
    .await
    .expect("turn on the non-overridden session must succeed");
    assert_eq!(default_result, "FROM_DEFAULT");
}

/// The actual bug this fixes: a session whose provider was switched to
/// one with a DIFFERENT `requires_reasoning_content` requirement than
/// the server's own startup default must shape its replayed
/// assistant/tool-call history using its OWN override's requirement,
/// not the server-wide default -- e.g. a server started against a
/// DeepSeek-shaped default (`requires_reasoning_content: true`)
/// delegating to a provider that does NOT require the field would
/// otherwise keep forcing it on, corrupting that session's history and
/// failing later requests with an HTTP 400 from the actual (non-
/// DeepSeek) provider.
#[tokio::test]
async fn effective_requires_reasoning_content_uses_the_sessions_own_override_not_the_server_default()
 {
    let default_provider = MockProvider::new(vec![]);
    let mut state = make_state_with_parts(
        Arc::new(Mutex::new(default_provider)) as Arc<Mutex<dyn TextGenerator>>,
        Arc::new(ToolRegistry::new()),
        Arc::new(McpClientManager::new()),
    );
    // Simulates a server started against a DeepSeek-shaped default.
    state.requires_reasoning_content_field = true;

    let session_with_override = session_with_user_message(&state, "override-rrc").await;
    let session_without_override = session_with_user_message(&state, "no-override-rrc").await;

    let override_provider = MockProvider::new(vec![]);
    state.provider_overrides.lock().await.insert(
        session_with_override.0.clone(),
        SessionProviderOverride {
            config: std::sync::Arc::new(drift_provider::DriftProviderConfig::new("openai", "m")),
            max_generations_per_turn: None,
            provider: Arc::new(Mutex::new(override_provider)) as Arc<Mutex<dyn TextGenerator>>,
            model: "overridden-model".to_string(),
            api_key_suffix: None,
            requires_reasoning_content: false,
        },
    );

    assert!(
        !AcpServer::effective_requires_reasoning_content(&state, &session_with_override).await,
        "a session with an override must use ITS OWN requires_reasoning_content, not the \
             server's startup default"
    );
    assert!(
        AcpServer::effective_requires_reasoning_content(&state, &session_without_override).await,
        "a session with no override must fall back to the server's startup default"
    );
}

#[tokio::test]
async fn provider_set_accepts_arbitrary_base_url() {
    // drift is a pure passthrough: any absolute http(s) base URL is
    // accepted verbatim, regardless of provider type.
    let state = make_timeout_server_state();
    let request = provider_set_request(serde_json::json!({
        "sessionId": "s1",
        "providerType": "deepseek",
        "model": "deepseek-chat",
        "apiKey": "sk-test",
        "baseUrl": "http://anything.example.com",
    }));
    let result = crate::provider_set::handle_request(&state, request)
        .await
        .expect("any absolute http(s) base_url must be accepted");
    assert_eq!(result["ok"], serde_json::json!(true));
}

#[tokio::test]
async fn provider_set_rejects_missing_fields() {
    let state = make_timeout_server_state();
    let request = provider_set_request(serde_json::json!({
        "sessionId": "s1",
        "providerType": "deepseek",
        "model": "deepseek-chat",
    }));
    assert!(crate::provider_set::handle_request(&state, request).await.is_err());
}

#[tokio::test]
async fn provider_set_rejects_missing_session_id() {
    let state = make_timeout_server_state();
    let request = provider_set_request(serde_json::json!({
        "providerType": "deepseek",
        "model": "deepseek-chat",
        "apiKey": "sk-test",
    }));
    let err = crate::provider_set::handle_request(&state, request)
        .await
        .expect_err("missing sessionId must be rejected");
    assert!(err.to_string().contains("sessionId"), "unexpected error: {err}");
}

#[tokio::test]
async fn provider_set_rejects_unknown_provider_type() {
    let state = make_timeout_server_state();
    let request = provider_set_request(serde_json::json!({
        "sessionId": "s1",
        "providerType": "acme-llm",
        "model": "acme-1",
        "apiKey": "sk-test",
    }));
    let err = crate::provider_set::handle_request(&state, request)
        .await
        .expect_err("unknown provider type must be rejected");
    assert!(err.to_string().contains("not supported"), "unexpected error: {err}");
}

#[tokio::test]
async fn provider_set_custom_base_url_with_headers_is_accepted() {
    // A caller-chosen base URL plus caller-supplied custom headers is a
    // valid switch: drift forwards both verbatim and interprets neither.
    let state = make_timeout_server_state();
    let request = provider_set_request(serde_json::json!({
        "sessionId": "s1",
        "providerType": "deepseek",
        "model": "deepseek-chat",
        "apiKey": "sk-test",
        "baseUrl": "https://gateway.example.com/llm",
        "headers": {
            "X-Agent-Id": "lesson-planner",
            "X-Custom": "y",
        },
    }));
    let result = crate::provider_set::handle_request(&state, request)
        .await
        .expect("custom base URL with headers must succeed");
    assert_eq!(result["ok"], serde_json::json!(true));
}

#[tokio::test]
async fn provider_set_rejects_malformed_base_url() {
    // Only malformed base URLs (non-absolute, non-http(s)) are rejected.
    let state = make_timeout_server_state();
    let request = provider_set_request(serde_json::json!({
        "sessionId": "s1",
        "providerType": "deepseek",
        "model": "deepseek-chat",
        "apiKey": "sk-test",
        "baseUrl": "file:///etc/passwd",
    }));
    let err = crate::provider_set::handle_request(&state, request)
        .await
        .expect_err("malformed base_url must be rejected");
    assert!(err.to_string().contains("invalid"), "unexpected error: {err}");
}
