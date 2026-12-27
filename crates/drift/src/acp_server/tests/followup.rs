use super::*;

// ========================================================================
// spawn_followup_turn tests
// ========================================================================

#[tokio::test]
async fn spawn_followup_turn_runs_a_turn_and_records_its_response() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![GenerateResponse {
        text: "followup ran".to_string(),
        is_finished: true,
        ..Default::default()
    }]))) as Arc<Mutex<dyn TextGenerator>>;
    state
        .session_manager
        .add_background_report(&session.id, Message::User("background completion".into()))
        .await
        .unwrap();

    AcpServer::spawn_followup_turn(state.clone(), session.id.clone(), Duration::ZERO);

    let mut saw_it = false;
    for _ in 0..100 {
        let messages = state.session_manager.get_messages(&session.id).await.unwrap();
        if messages.iter().any(|m| match m {
            Message::Assistant(a) => matches!(
                &a.content,
                LanguageModelResponseContentType::Text(t) if t == "followup ran"
            ),
            _ => false,
        }) {
            saw_it = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(saw_it, "spawn_followup_turn must actually run a turn and record its response");
}

#[tokio::test]
async fn an_input_source_line_becomes_a_user_message_and_starts_a_turn() {
    use crate::input_source::InputHost;
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![GenerateResponse {
        text: "answered the line".to_string(),
        is_finished: true,
        ..Default::default()
    }]))) as Arc<Mutex<dyn TextGenerator>>;

    let host = crate::input_acp::AcpInputHost::new(state.clone(), session.id.clone());
    host.deliver("deploy finished".to_string()).await;

    let mut answered = false;
    for _ in 0..100 {
        let messages = state.session_manager.get_messages(&session.id).await.unwrap();
        answered = messages.iter().any(|m| match m {
            Message::Assistant(a) => matches!(
                &a.content,
                LanguageModelResponseContentType::Text(t) if t == "answered the line"
            ),
            _ => false,
        });
        if answered {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(answered, "a line must start a turn that answers it");
    let messages = state.session_manager.get_messages(&session.id).await.unwrap();
    assert_eq!(user_texts(&messages), ["deploy finished"]);
}

#[tokio::test]
async fn input_acp_context_follows_the_policy_and_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    let plain = crate::input_acp::context(&state, &session.id).await;
    assert!(!plain.disabled_by_policy, "no policy: allowed");
    assert_eq!(plain.max_tasks, crate::background_exec::DEFAULT_MAX_BACKGROUND_TASKS);

    let policy = |disable_shell_escape| {
        Some(Arc::new(drift_core::WorkerPolicy { disable_shell_escape, ..Default::default() }))
    };
    state.config = Arc::new(crate::config::DriftConfig {
        worker_policy: policy(true),
        max_background_tasks: Some(3),
        ..Default::default()
    });
    let locked = crate::input_acp::context(&state, &session.id).await;
    assert!(locked.disabled_by_policy, "the policy forbids the shell escape");
    assert_eq!(locked.max_tasks, 3);

    state.config =
        Arc::new(crate::config::DriftConfig { worker_policy: policy(false), ..Default::default() });
    let open = crate::input_acp::context(&state, &session.id).await;
    assert!(!open.disabled_by_policy, "a policy that leaves the escape on allows it");
    assert_eq!(open.session_id, session.id);
}

#[tokio::test]
async fn an_input_source_line_interrupts_and_inserts_before_pending_turns() {
    use crate::input_source::InputHost;
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    state.provider = Arc::new(Mutex::new(MockProvider::new(vec![GenerateResponse {
        text: "answered queued input".to_string(),
        is_finished: true,
        ..Default::default()
    }])));
    // Model an active turn holding the same guard and cancellation
    // token as a real ACP prompt.
    let lock = state.session_manager.turn_guard(&session.id).await;
    let guard = state
        .connections
        .prompts
        .enqueue(&session.id.0, "test")
        .unwrap()
        .begin(lock.clone())
        .await
        .unwrap();
    let running = guard.token();
    let waiting = state.connections.prompts.enqueue(&session.id.0, "ordinary").unwrap();
    state.cancellations.lock().await.insert(session.id.0.clone(), running.clone());

    let host = crate::input_acp::AcpInputHost::new(state.clone(), session.id.clone());
    host.deliver("next input".to_string()).await;

    assert!(running.is_cancelled(), "new input must abort the current turn");
    assert_eq!(state.connections.prompts.len(&session.id.0), 2);
    assert_eq!(state.connections.prompts.list(&session.id.0)[0]["source"], "input");
    let messages = state.session_manager.get_messages(&session.id).await.unwrap();
    assert!(user_texts(&messages).is_empty(), "pending input must not mutate active history");

    // Simulate aborted turn cleanup, then allow the queued input to run.
    remove_cancel_token_if_same(&state.cancellations, &session.id.0, &running).await;
    drop(guard);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let messages = state.session_manager.get_messages(&session.id).await.unwrap();
            if messages.iter().any(|m| match m {
                Message::Assistant(a) => matches!(
                    &a.content,
                    LanguageModelResponseContentType::Text(t) if t == "answered queued input"
                ),
                _ => false,
            }) {
                assert_eq!(user_texts(&messages), ["next input"]);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("queued input must execute when the current turn finishes");
    assert_eq!(state.connections.prompts.len(&session.id.0), 1);
    assert!(waiting.begin(lock).await.is_some());
    assert!(running.is_cancelled());
}

/// A mock model that records the role of the LAST message of every request it receives, so a
/// test can see exactly what the provider would have been sent.
struct TailRecorder {
    tails: Arc<std::sync::Mutex<Vec<&'static str>>>,
    replies: std::sync::Mutex<std::collections::VecDeque<String>>,
}

impl TailRecorder {
    fn role_of(m: &Message) -> &'static str {
        match m {
            Message::System(_) => "system",
            Message::User(_) => "user",
            Message::Assistant(_) => "assistant",
            Message::Tool(_) => "tool",
            _ => "other",
        }
    }
}

#[async_trait]
impl TextGenerator for TailRecorder {
    async fn generate_text(&mut self, messages: Messages) -> DriftProviderResult<GenerateResponse> {
        self.generate_text_with_tools(messages, None).await
    }
    async fn generate_text_with_tools(
        &mut self,
        messages: Messages,
        _tools: Option<ToolList>,
    ) -> DriftProviderResult<GenerateResponse> {
        self.tails.lock().unwrap().push(messages.last().map(Self::role_of).unwrap_or("none"));
        let text = self.replies.lock().unwrap().pop_front().unwrap_or_else(|| "ok".into());
        Ok(GenerateResponse { text, is_finished: true, ..Default::default() })
    }
}

/// THE BUG: a background completion appends its summary (a user message) and starts a follow-up
/// turn. Between those two steps another turn - a wakeup or an earlier follow-up that already
/// held the session - can finish and append its own assistant reply. The follow-up then wins
/// the turn guard with the history ENDING IN AN ASSISTANT MESSAGE, and sends exactly that to the
/// provider. Anthropic rejects it ("does not support assistant message prefill").
#[tokio::test]
async fn a_followup_never_sends_the_provider_a_history_that_ends_with_an_assistant_message() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    let tails = Arc::new(std::sync::Mutex::new(Vec::new()));
    state.provider = Arc::new(tokio::sync::Mutex::new(TailRecorder {
        tails: tails.clone(),
        replies: Default::default(),
    })) as Arc<Mutex<dyn TextGenerator>>;

    // Hold the turn guard, as the earlier turn would be.
    let guard_lock = state.session_manager.turn_guard(&session.id).await;
    let held = guard_lock.lock().await;

    // 1. the background task finishes and appends its report (what spawn_web_crawl does) ...
    state
        .session_manager
        .add_background_report(
            &session.id,
            Message::User("[background task 1] crawl finished".into()),
        )
        .await
        .unwrap();
    // 2. ... and asks for a follow-up, which queues behind the guard.
    AcpServer::spawn_followup_turn(state.clone(), session.id.clone(), Duration::ZERO);
    tokio::time::sleep(Duration::from_millis(50)).await;
    // 3. The earlier turn, which already read the history before the report landed, ends and
    //    appends its own assistant reply AFTER the report.
    state
        .session_manager
        .add_message(
            &session.id,
            Message::Assistant("earlier turn's late reply".to_string().into()),
        )
        .await
        .unwrap();
    drop(held);

    // The follow-up now runs.
    for _ in 0..100 {
        if !tails.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let seen = tails.lock().unwrap().clone();
    assert!(!seen.is_empty(), "the follow-up should have called the provider");
    assert!(
        seen.iter().all(|r| *r == "user" || *r == "tool"),
        "the provider was sent a conversation ending in {seen:?}; \
             Anthropic rejects an assistant-final request with a 400"
    );
}

/// The common case must be untouched: when the report is the tail (nothing finished in between)
/// no reminder is added, so the model sees exactly the report and nothing else.
#[tokio::test]
async fn a_followup_adds_no_reminder_when_the_history_already_ends_with_the_report() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    let tails = Arc::new(std::sync::Mutex::new(Vec::new()));
    state.provider = Arc::new(tokio::sync::Mutex::new(TailRecorder {
        tails: tails.clone(),
        replies: Default::default(),
    })) as Arc<Mutex<dyn TextGenerator>>;
    state
        .session_manager
        .add_background_report(&session.id, Message::User("[background task 1] done".into()))
        .await
        .unwrap();
    AcpServer::spawn_followup_turn(state.clone(), session.id.clone(), Duration::ZERO);
    for _ in 0..100 {
        if !tails.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let users: Vec<String> = state
        .session_manager
        .get_messages(&session.id)
        .await
        .unwrap()
        .iter()
        .filter_map(|m| match m {
            Message::User(u) => Some(u.content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(users, ["[background task 1] done"], "no reminder was added: {users:?}");
}

/// The report must still be answerable after the fix: the late assistant reply stays in
/// history, the report stays before it, and the model is asked once more at the end.
#[tokio::test]
async fn after_the_fix_the_report_and_the_late_reply_are_both_kept_and_the_model_is_asked() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    let tails = Arc::new(std::sync::Mutex::new(Vec::new()));
    state.provider = Arc::new(tokio::sync::Mutex::new(TailRecorder {
        tails: tails.clone(),
        replies: std::sync::Mutex::new(["handled the report".to_string()].into()),
    })) as Arc<Mutex<dyn TextGenerator>>;
    let lock = state.session_manager.turn_guard(&session.id).await;
    let held = lock.lock().await;
    state
        .session_manager
        .add_background_report(&session.id, Message::User("[background task 1] done".into()))
        .await
        .unwrap();
    AcpServer::spawn_followup_turn(state.clone(), session.id.clone(), Duration::ZERO);
    tokio::time::sleep(Duration::from_millis(50)).await;
    state
        .session_manager
        .add_message(&session.id, Message::Assistant("late reply".to_string().into()))
        .await
        .unwrap();
    drop(held);
    for _ in 0..100 {
        if state.session_manager.get_messages(&session.id).await.unwrap().len() >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let roles: Vec<&'static str> = state
        .session_manager
        .get_messages(&session.id)
        .await
        .unwrap()
        .iter()
        .map(TailRecorder::role_of)
        .collect();
    assert_eq!(
        roles,
        ["user", "assistant", "user", "assistant"],
        "report, late reply, reminder, then the model's answer: {roles:?}"
    );
    assert_eq!(
        tails.lock().unwrap().as_slice(),
        ["user"],
        "the model was asked exactly once, on a user tail"
    );
}

#[tokio::test]
async fn ensure_history_ends_with_user_leaves_user_and_tool_tails_alone_and_fixes_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = make_state_with_persisted_session(dir.path()).await;
    let sm = &state.session_manager;
    // empty -> needs one
    assert!(AcpServer::ensure_history_ends_with_user(&state, &session.id, "r").await.unwrap());
    // now ends with user -> untouched
    assert!(!AcpServer::ensure_history_ends_with_user(&state, &session.id, "r").await.unwrap());
    sm.add_message(&session.id, Message::Assistant("a".to_string().into())).await.unwrap();
    // assistant tail -> fixed
    assert!(AcpServer::ensure_history_ends_with_user(&state, &session.id, "r2").await.unwrap());
    let last = sm.get_messages(&session.id).await.unwrap().pop().unwrap();
    assert!(matches!(&last, Message::User(u) if u.content == "r2"));

    // A tool-result tail is a valid thing to answer (the model asked for it): leave it alone.
    // Appending a user message there would split a tool call from the turn that consumes it.
    let tool = AcpServer::create_tool_message(&ToolResult {
        name: "file_read".into(),
        content: serde_json::json!("x"),
        is_error: false,
        id: Some("c1".into()),
    });
    sm.add_message(&session.id, tool).await.unwrap();
    let before = sm.get_messages(&session.id).await.unwrap().len();
    assert!(!AcpServer::ensure_history_ends_with_user(&state, &session.id, "r3").await.unwrap());
    assert_eq!(sm.get_messages(&session.id).await.unwrap().len(), before, "nothing was appended");
}

#[tokio::test]
async fn spawn_followup_turn_yields_when_a_turn_is_already_in_flight() {
    // Simulate a real `session/prompt` already holding the session's
    // turn guard AND having registered its own cancel token in
    // `state.cancellations` (exactly what `handle_prompt_request` does
    // before running a turn) -- the follow-up must detect the
    // already-registered token once it acquires the (currently free)
    // guard, and yield entirely rather than racing for the session.
    // The mock provider has only ONE response queued and it must never
    // be consumed by the follow-up (it isn't run at all in this test,
    // simulating the in-flight turn still being mid-generation).
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
    state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![GenerateResponse {
        text: "must never be consumed by the follow-up".to_string(),
        is_finished: true,
        ..Default::default()
    }]))) as Arc<Mutex<dyn TextGenerator>>;

    let in_flight_token = CancelToken::default();
    state.cancellations.lock().await.insert(session.id.0.clone(), in_flight_token.clone());

    AcpServer::spawn_followup_turn(state.clone(), session.id.clone(), Duration::ZERO);
    // Give the spawned task time to acquire the (free) turn guard,
    // observe the already-registered token, and yield.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The in-flight token must be untouched (still registered, not
    // replaced or cancelled by the follow-up).
    assert!(
        state
            .cancellations
            .lock()
            .await
            .get(&session.id.0)
            .is_some_and(|t| t.same_token(&in_flight_token)),
        "the follow-up must not disturb an already-registered cancel token"
    );

    // No assistant message from the follow-up's own turn must have
    // been recorded -- it must have yielded without ever running.
    let messages = state.session_manager.get_messages(&session.id).await.unwrap();
    assert!(
        !messages.iter().any(|m| matches!(m, Message::Assistant(_))),
        "a follow-up turn must not run at all while another turn is already in flight: \
             {messages:?}"
    );
}
