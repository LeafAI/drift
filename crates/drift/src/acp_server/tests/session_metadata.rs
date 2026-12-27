use super::*;

// ========================================================================
// Per-session cwd tests (make_session_context)
// ========================================================================

#[tokio::test]
async fn make_session_context_prefers_the_sessions_own_cwd_over_the_process_cwd() {
    // Two sessions in the same resident drift process must each get
    // their OWN cwd in the `SessionContext` their tool calls execute
    // against, not the single process-global `std::env::current_dir()`.
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;

    let session_b = state.session_manager.create_session("Session B".to_string()).await;

    state
        .session_manager
        .set_session_cwd(&session.id, std::path::PathBuf::from("/tmp/project-a"))
        .await
        .unwrap();
    state
        .session_manager
        .set_session_cwd(&session_b.id, std::path::PathBuf::from("/tmp/project-b"))
        .await
        .unwrap();

    let ctx_a = AcpServer::make_session_context(&state, &session.id).await;
    let ctx_b = AcpServer::make_session_context(&state, &session_b.id).await;

    assert_eq!(ctx_a.cwd, std::path::PathBuf::from("/tmp/project-a"));
    assert_eq!(ctx_b.cwd, std::path::PathBuf::from("/tmp/project-b"));
    assert_ne!(ctx_a.cwd, ctx_b.cwd, "each session's tool-call cwd is independent");
}

#[tokio::test]
async fn make_session_context_falls_back_to_process_cwd_when_session_has_none() {
    // A session that never had `set_session_cwd` called (created before
    // this existed, or a workflow/test session) must keep resolving to
    // the process cwd, preserving the pre-existing single-directory
    // behavior exactly.
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;

    let ctx = AcpServer::make_session_context(&state, &session.id).await;

    let expected = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    assert_eq!(ctx.cwd, expected);
}

// ========================================================================
// build_session_metadata_meta tests (session/load, session/resume _meta)
// ========================================================================

#[tokio::test]
async fn build_session_metadata_meta_reports_cwd_title_and_counts() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;
    state
        .session_manager
        .set_session_cwd(&session.id, std::path::PathBuf::from("/tmp/meta-test-project"))
        .await
        .unwrap();
    state.session_manager.add_message(&session.id, Message::User("hello".into())).await.unwrap();
    state
        .session_manager
        .add_message(&session.id, Message::Assistant("hi there".to_string().into()))
        .await
        .unwrap();

    let meta = AcpServer::build_session_metadata_meta(&state, &session.id.0).await;

    assert_eq!(meta["sessionId"], serde_json::json!(session.id.0));
    assert_eq!(meta["title"], serde_json::json!("ACP Session"));
    assert_eq!(meta["cwd"], serde_json::json!("/tmp/meta-test-project"));
    assert_eq!(meta["messageCount"], serde_json::json!(2));
    assert_eq!(meta["effectiveMode"], serde_json::json!("enforce"));
    assert!(meta["createdAt"].is_string(), "createdAt must be a string timestamp");
    assert!(
        meta["lastUserMessageAt"].is_string(),
        "lastUserMessageAt must be reported when a user message exists"
    );
    assert!(
        meta["lastActivityAt"].is_string(),
        "lastActivityAt must be reported when any message exists"
    );
    assert!(meta["tokenUsage"].is_object(), "tokenUsage must be a serialized object");
}

#[test]
fn mask_api_key_suffix_returns_only_the_last_four_characters() {
    assert_eq!(mask_api_key_suffix(Some("sk-ant-api03-abcd1234")), Some("1234".to_string()));
    assert_eq!(mask_api_key_suffix(Some("abcd")), Some("abcd".to_string()));
}

#[test]
fn mask_api_key_suffix_returns_none_for_missing_empty_or_too_short_keys() {
    assert_eq!(mask_api_key_suffix(None), None);
    assert_eq!(mask_api_key_suffix(Some("")), None);
    assert_eq!(mask_api_key_suffix(Some("abc")), None, "3 chars is too short to mask usefully");
}

#[test]
fn mask_api_key_suffix_never_panics_on_a_multi_byte_boundary() {
    // A key ending in multi-byte UTF-8 characters must not panic when
    // sliced by byte offset -- this is exactly the class of bug a naive
    // `&key[key.len() - 4..]` str-index slice would risk.
    let key = "sk-test-🔑🔑";
    assert!(mask_api_key_suffix(Some(key)).is_some());
}

#[tokio::test]
async fn build_session_metadata_meta_reports_the_active_model_and_masked_key_suffix() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;
    *state.model.write().await = "gpt-4o-mini".to_string();
    *state.api_key_suffix.write().await = Some("wxyz".to_string());

    let meta = AcpServer::build_session_metadata_meta(&state, &session.id.0).await;

    assert_eq!(meta["model"], serde_json::json!("gpt-4o-mini"));
    assert_eq!(meta["apiKeySuffix"], serde_json::json!("wxyz"));
}

#[tokio::test]
async fn build_session_metadata_meta_reports_null_api_key_suffix_when_absent() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;

    let meta = AcpServer::build_session_metadata_meta(&state, &session.id.0).await;

    assert_eq!(
        meta["apiKeySuffix"],
        serde_json::Value::Null,
        "no api key configured must report null, not omit the field entirely"
    );
}

/// Regression test: `createdAt` must come from the same persisted
/// `SessionMetadata` `session/list` reads, not a reconstruction from
/// `Session.created_at`'s in-memory `u64` (whole-seconds precision) --
/// the two used to diverge (sub-second precision lost in the
/// reconstruction), breaking "session/list must match session/load for
/// the same session".
#[tokio::test]
async fn build_session_metadata_meta_created_at_matches_persisted_metadata_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;

    let meta = AcpServer::build_session_metadata_meta(&state, &session.id.0).await;
    let persisted = state.session_manager.get_persisted_metadata(&session.id).await.unwrap();

    assert_eq!(
        meta["createdAt"],
        serde_json::json!(persisted.created_at),
        "build_session_metadata_meta's createdAt must exactly match the persisted \
             SessionMetadata's created_at, not a lower-precision reconstruction"
    );
}

#[tokio::test]
async fn build_session_metadata_meta_last_user_message_at_ignores_trailing_non_user_messages() {
    // The most recent message overall is the assistant's reply, not the
    // user's -- lastUserMessageAt must still point at the user turn,
    // while lastActivityAt reflects the truly last message (the reply).
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;
    state.session_manager.add_message(&session.id, Message::User("question".into())).await.unwrap();
    state
        .session_manager
        .add_message(&session.id, Message::Assistant("answer".to_string().into()))
        .await
        .unwrap();

    let meta = AcpServer::build_session_metadata_meta(&state, &session.id.0).await;
    let messages = state.session_manager.get_messages(&session.id).await.unwrap();
    let times = state.session_manager.get_session(&session.id).await.unwrap().message_times;

    // The user message is index 0 (created before the assistant reply),
    // so its timestamp must be <= the last message's timestamp, and
    // lastUserMessageAt must not equal the assistant's own timestamp
    // when they differ.
    assert_eq!(messages.len(), 2);
    let user_ts = times[0].to_rfc3339();
    let last_ts = times[1].to_rfc3339();
    assert_eq!(meta["lastUserMessageAt"], serde_json::json!(user_ts));
    assert_eq!(meta["lastActivityAt"], serde_json::json!(last_ts));
}

#[tokio::test]
async fn build_session_metadata_meta_omits_optional_fields_for_an_empty_session() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;

    let meta = AcpServer::build_session_metadata_meta(&state, &session.id.0).await;

    assert_eq!(meta["sessionId"], serde_json::json!(session.id.0));
    assert_eq!(meta["messageCount"], serde_json::json!(0));
    assert!(!meta.contains_key("cwd"), "no cwd was ever set, so it must be omitted entirely");
    assert!(
        !meta.contains_key("lastUserMessageAt"),
        "no user message exists yet, so it must be omitted entirely"
    );
    assert!(
        !meta.contains_key("lastActivityAt"),
        "no messages exist yet, so it must be omitted entirely"
    );
}

#[tokio::test]
async fn build_session_metadata_meta_returns_empty_map_for_an_unknown_session() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _session) = make_state_with_persisted_session(dir.path()).await;

    let meta = AcpServer::build_session_metadata_meta(&state, "no-such-session").await;

    assert!(meta.is_empty(), "an unknown session id must yield an empty map, not an error");
}

#[tokio::test]
async fn session_info_update_persists_title_and_notifies_the_client() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::SESSION_INFO_UPDATE_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "title": "Fix the login bug" }),
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionNotification>();

    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &Some(tx), None, None, &tc)
            .await;

    assert!(!result.is_error, "session_info_update must succeed: {:?}", result.content);
    assert_eq!(result.content["updated"], serde_json::json!(["title"]));

    // Persisted metadata actually changed.
    let listed = state.session_manager.list_persisted_sessions().await.unwrap();
    let entry = listed.iter().find(|m| m.id == session.id.0).expect("session listed");
    assert_eq!(entry.name, "Fix the login bug");

    // The client was notified live via SessionInfoUpdate, not just on a
    // later session/list.
    let notification = rx.try_recv().expect("a SessionInfoUpdate notification must be sent");
    match notification.update {
        SessionUpdate::SessionInfoUpdate(update) => {
            assert_eq!(
                update.title,
                agent_client_protocol::schema::MaybeUndefined::Value(
                    "Fix the login bug".to_string()
                )
            );
        }
        other => panic!("expected SessionInfoUpdate, got {other:?}"),
    }
}

#[tokio::test]
async fn session_info_update_requires_at_least_one_field() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::SESSION_INFO_UPDATE_TOOL_NAME.to_string(),
        arguments: serde_json::json!({}),
    };

    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;

    assert!(result.is_error, "an empty session_info_update call must be a structured error");
}

#[tokio::test]
async fn session_info_update_without_a_sink_still_persists_the_title() {
    // No live notification channel wired (e.g. a workflow step with no
    // ACP connection) -- send_session_info_update must no-op cleanly,
    // but the persisted metadata write must still happen.
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;

    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::SESSION_INFO_UPDATE_TOOL_NAME.to_string(),
        arguments: serde_json::json!({ "title": "Background task title" }),
    };

    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;

    assert!(!result.is_error, "must succeed even with no notification sink: {result:?}");
    let listed = state.session_manager.list_persisted_sessions().await.unwrap();
    let entry = listed.iter().find(|m| m.id == session.id.0).expect("session listed");
    assert_eq!(entry.name, "Background task title");
}
