use super::*;

/// Provider mock whose generations only complete once `parties` of them are
/// in flight at the same moment (a rendezvous). Two sessions generating
/// through one shared provider can therefore both finish only if the server
/// really lets them run in parallel. If it serializes them behind a lock
/// held for the whole call, the rendezvous never fills and the wait times
/// out.
///
/// `detachable` says whether it supports `snapshot`, as every real provider
/// does; without it the server has to fall back to serializing.
#[derive(Clone)]
struct RendezvousProvider {
    barrier: Arc<tokio::sync::Barrier>,
    detachable: bool,
}

impl RendezvousProvider {
    async fn rendezvous(&self) -> DriftProviderResult<GenerateResponse> {
        tokio::time::timeout(Duration::from_secs(30), self.barrier.wait())
            .await
            .map(|_| ok_text("done"))
            .map_err(|_| {
                DriftProviderError::InvalidConfig(
                    "generations were serialized: the other session never reached the provider"
                        .into(),
                )
            })
    }
}

#[async_trait]
impl TextGenerator for RendezvousProvider {
    async fn generate_text(
        &mut self,
        _messages: Messages,
    ) -> DriftProviderResult<GenerateResponse> {
        self.rendezvous().await
    }
    async fn generate_text_with_tools(
        &mut self,
        _messages: Messages,
        _tools: Option<ToolList>,
    ) -> DriftProviderResult<GenerateResponse> {
        self.rendezvous().await
    }
    async fn snapshot(&self) -> Option<Box<dyn TextGenerator>> {
        self.detachable.then(|| Box::new(self.clone()) as Box<dyn TextGenerator>)
    }
}

/// Adds one more ready-to-run session (system + one user message) to an
/// existing test state.
async fn seed_session(state: &ServerState) -> DriftSessionId {
    use aisdk::core::messages::{Message, SystemMessage, UserMessage};
    let session = state.session_manager.create_session("t".to_string()).await;
    let sid = session.id.clone();
    for m in [Message::System(SystemMessage::new("sys")), Message::User(UserMessage::new("hello"))]
    {
        state.session_manager.add_message(&sid, m).await.unwrap();
    }
    sid
}

/// Runs one turn on each of two sessions of the same server state at once,
/// both generating through the single shared provider.
async fn run_two_sessions(
    provider: RendezvousProvider,
) -> (Result<String, AcpServerError>, Result<String, AcpServerError>) {
    let compaction = CompactionConfig {
        enabled: false,
        keep_recent_messages: 8,
        max_rounds: 2,
        ..Default::default()
    };
    let (state, sid_a) = state_with_context_usage(provider, compaction, 100_000, 0).await;
    let sid_b = seed_session(&state).await;
    tokio::join!(
        AcpServer::run_tool_calling_loop(state.clone(), &sid_a, None, None, None, None),
        AcpServer::run_tool_calling_loop(state.clone(), &sid_b, None, None, None, None),
    )
}

#[tokio::test(start_paused = true)]
async fn two_sessions_generate_in_parallel_through_the_shared_provider() {
    // Each generation waits for the other to be in flight too, so this only
    // passes if neither session holds the shared provider while generating.
    let provider =
        RendezvousProvider { barrier: Arc::new(tokio::sync::Barrier::new(2)), detachable: true };
    let (a, b) = run_two_sessions(provider).await;
    assert_eq!(a.expect("session A"), "done");
    assert_eq!(b.expect("session B"), "done");
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_cannot_be_snapshotted_is_still_used_one_session_at_a_time() {
    // No rendezvous here (a barrier of one): both turns must still finish,
    // just serialized behind the provider's lock as before.
    let provider =
        RendezvousProvider { barrier: Arc::new(tokio::sync::Barrier::new(1)), detachable: false };
    let (a, b) = run_two_sessions(provider).await;
    assert_eq!(a.expect("session A"), "done");
    assert_eq!(b.expect("session B"), "done");
}

/// End to end through the provider stack the server really runs on
/// (`HotSwapProvider` over a `DriftProvider` speaking HTTP): while one
/// session's request is waiting on a slow model, another session's request
/// must already be on its way, not queued behind it. Arrival times are
/// recorded at the endpoint, so the check does not depend on how fast the
/// machine is: serialized requests arrive a full response-delay apart.
#[tokio::test]
async fn two_sessions_reach_a_slow_model_endpoint_at_the_same_time() {
    const MODEL_DELAY: Duration = Duration::from_millis(1000);
    let arrivals = Arc::new(std::sync::Mutex::new(Vec::<std::time::Instant>::new()));
    let mock_server = MockServer::start().await;
    let recorded = arrivals.clone();
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(move |_: &Request| {
            recorded.lock().unwrap().push(std::time::Instant::now());
            ResponseTemplate::new(200).set_delay(MODEL_DELAY).set_body_json(json!({
                "id": "msg_1",
                "model": "test-model",
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "ok"}],
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }))
        })
        .mount(&mock_server)
        .await;

    let config = DriftProviderConfig::new("anthropic-compatible", "test-model")
        .with_api_key("test-key")
        .with_base_url(mock_server.uri());
    let inner: drift_provider::SharedProvider =
        Arc::new(Mutex::new(DriftProvider::new(config).unwrap()));
    let provider = Arc::new(Mutex::new(drift_provider::HotSwapProvider::new(inner)))
        as Arc<Mutex<dyn TextGenerator>>;
    let state = make_state_with_parts(
        provider,
        Arc::new(ToolRegistry::new()),
        Arc::new(McpClientManager::new()),
    );
    let a = session_with_user_message(&state, "parallel-a").await;
    let b = session_with_user_message(&state, "parallel-b").await;

    let (ra, rb) = tokio::join!(
        AcpServer::run_tool_calling_loop(state.clone(), &a, None, None, None, None),
        AcpServer::run_tool_calling_loop(state.clone(), &b, None, None, None, None),
    );
    assert_eq!(ra.expect("session A"), "ok");
    assert_eq!(rb.expect("session B"), "ok");

    let arrivals = arrivals.lock().unwrap();
    assert_eq!(arrivals.len(), 2, "each session makes exactly one model request");
    let gap = arrivals[1].duration_since(arrivals[0]);
    assert!(
        gap < MODEL_DELAY / 2,
        "the second session's request reached the model {gap:?} after the first;              it was queued behind the first session's in-flight request"
    );
}

/// A response discarded at the output limit is explained to the model and
/// retried, its tokens are counted, and the retries are bounded.
#[tokio::test]
async fn a_response_cut_off_at_the_output_limit_is_explained_and_retried_a_bounded_number_of_times()
{
    let cut = || {
        Err(DriftProviderError::MaxTokensNoOutput {
            detail: "a `file_write` tool call was cut off".into(),
            usage: Some(drift_provider::TokenUsage { output_tokens: 100, ..Default::default() }),
            model: None,
        })
    };
    let run = |results: Vec<DriftProviderResult<GenerateResponse>>| async move {
        let provider = QueueProvider { results: std::sync::Mutex::new(results.into()) };
        let state = make_state_with_parts(
            Arc::new(Mutex::new(provider)),
            Arc::new(ToolRegistry::new()),
            Arc::new(McpClientManager::new()),
        );
        let sid = session_with_user_message(&state, "limit").await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let out =
            AcpServer::run_tool_calling_loop(state.clone(), &sid, None, Some(tx), None, None).await;
        let mut usage_updates = 0;
        while let Ok(n) = rx.try_recv() {
            usage_updates += usize::from(matches!(n.update, SessionUpdate::UsageUpdate(_)));
        }
        let msgs = state.session_manager.get_messages(&sid).await.unwrap();
        let notices = msgs
                .iter()
                .filter(|m| {
                    matches!(m, Message::User(u) if u.content.to_string().contains("`file_write` tool call was cut off"))
                })
                .count();
        (out, notices, usage_updates)
    };

    let (out, notices, usage_updates) = run(vec![cut(), Ok(text_only_response("done"))]).await;
    assert_eq!(out.expect("recovers"), "done");
    assert_eq!((notices, usage_updates), (1, 1));

    let (out, notices, usage_updates) = run(vec![cut(), cut(), cut()]).await;
    assert!(out.expect_err("gives up").to_string().contains("max_tokens"));
    assert_eq!((notices, usage_updates), (2, 3));
}

/// Text cut off at the output limit is not the end of the turn.
#[tokio::test]
async fn text_cut_off_at_the_output_limit_is_continued_a_bounded_number_of_times() {
    let cut = |t: &str| Ok(GenerateResponse { truncated: true, ..text_only_response(t) });
    let run = |results: Vec<DriftProviderResult<GenerateResponse>>| async move {
        let provider = QueueProvider { results: std::sync::Mutex::new(results.into()) };
        let state = make_state_with_parts(
            Arc::new(Mutex::new(provider)),
            Arc::new(ToolRegistry::new()),
            Arc::new(McpClientManager::new()),
        );
        let sid = session_with_user_message(&state, "cut").await;
        let out =
            AcpServer::run_tool_calling_loop(state.clone(), &sid, None, None, None, None).await;
        (out.unwrap(), state.session_manager.get_messages(&sid).await.unwrap())
    };

    let (out, msgs) = run(vec![cut("The spec is"), Ok(text_only_response("clear."))]).await;
    assert_eq!(out, "clear.");
    assert!(
        matches!(&msgs[1..3], [Message::Assistant(_), Message::User(u)] if u.content.to_string().contains("cut off")),
        "the partial text stays in the history, followed by the notice"
    );

    // Always truncated: stop after two continuations and keep the last text.
    let (out, _) = run(vec![cut("a"), cut("b"), cut("c")]).await;
    assert_eq!(out, "c");
}

/// Three identical failing edits in a row: the third tool result carries
/// the stall notice, the earlier ones do not, and the turn still ends
/// normally once the model stops calling tools.
#[tokio::test]
async fn a_model_repeating_a_failing_edit_is_told_so_on_the_third_result() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("x.rs");
    std::fs::write(&file, "fn a() {}\n").unwrap();
    let call = || ToolCall {
        name: "file_edit".into(),
        arguments: json!({"path": file.to_str().unwrap(), "old_string": "nope", "new_string": "y"}),
        id: Some("c".into()),
    };
    let calling =
        || GenerateResponse { tool_calls: vec![call()], is_finished: false, ..Default::default() };
    let provider = QueueProvider {
        results: std::sync::Mutex::new(
            [Ok(calling()), Ok(calling()), Ok(calling()), Ok(text_only_response("done"))].into(),
        ),
    };
    let registry = crate::build_tool_registry(&crate::config::DriftConfig::default(), None);
    let state = make_state_with_parts(
        Arc::new(Mutex::new(provider)),
        Arc::new(registry),
        Arc::new(McpClientManager::new()),
    );
    let sid = session_with_user_message(&state, "edit it").await;
    let reply = AcpServer::run_tool_calling_loop(state.clone(), &sid, None, None, None, None)
        .await
        .expect("turn");
    assert_eq!(reply, "done");

    let msgs = state.session_manager.get_messages(&sid).await.unwrap();
    let tool_outputs: Vec<String> = msgs
        .iter()
        .filter_map(|m| match m {
            Message::Tool(t) => Some(format!("{:?}", t.output)),
            _ => None,
        })
        .collect();
    assert_eq!(tool_outputs.len(), 3, "{tool_outputs:?}");
    assert!(!tool_outputs[0].contains("drift_notice"), "{}", tool_outputs[0]);
    assert!(!tool_outputs[1].contains("drift_notice"), "{}", tool_outputs[1]);
    assert!(
        tool_outputs[2].contains("drift_notice") && tool_outputs[2].contains("3 times in a row"),
        "{}",
        tool_outputs[2]
    );
}

#[tokio::test]
async fn a_shell_command_that_only_reads_files_gets_a_hint_once() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("x.txt");
    std::fs::write(&file, "hello").unwrap();
    let calling = |command: &str| GenerateResponse {
        tool_calls: vec![ToolCall {
            name: "shell_exec".into(),
            arguments: json!({ "command": command }),
            id: Some("c".into()),
        }],
        is_finished: false,
        ..Default::default()
    };
    let cat = format!("cat '{}'", file.display());
    let provider = QueueProvider {
        results: std::sync::Mutex::new(
            [
                Ok(calling("echo hi")),
                Ok(calling(&cat)),
                Ok(calling(&cat)),
                Ok(text_only_response("done")),
            ]
            .into(),
        ),
    };
    let mut registry = crate::build_tool_registry(&crate::config::DriftConfig::default(), None);
    registry.set_permissions(drift_core::permissions::PermissionSet::from_allowed_patterns(["*"]));
    let state = make_state_with_parts(
        Arc::new(Mutex::new(provider)),
        Arc::new(registry),
        Arc::new(McpClientManager::new()),
    );
    let sid = session_with_user_message(&state, "read it").await;
    AcpServer::run_tool_calling_loop(state.clone(), &sid, None, None, None, None)
        .await
        .expect("turn");
    let msgs = state.session_manager.get_messages(&sid).await.unwrap();
    let outputs: Vec<String> = msgs
        .iter()
        .filter_map(|m| match m {
            Message::Tool(t) => Some(format!("{:?}", t.output)),
            _ => None,
        })
        .collect();
    assert_eq!(outputs.len(), 3, "{outputs:?}");
    assert!(!outputs[0].contains("drift_notice"), "{}", outputs[0]);
    assert!(outputs[1].contains("file_read"), "{}", outputs[1]);
    assert!(!outputs[2].contains("drift_notice"), "said once: {}", outputs[2]);
}

#[tokio::test]
async fn refusal_and_usage_only_response_fail_without_empty_assistant_message() {
    for refused in [true, false] {
        let usage = drift_provider::TokenUsage {
            input_tokens: 55,
            cache_read_tokens: 400701,
            ..Default::default()
        };
        let response = if refused {
            Err(DriftProviderError::ProviderRefusal {
                usage: Some(usage.clone()),
                model: Some("mock-model".into()),
            })
        } else {
            Ok(GenerateResponse { usage: Some(usage.clone()), ..Default::default() })
        };
        // A second generation would panic: neither error may retry automatically.
        let provider = QueueProvider { results: std::sync::Mutex::new([response].into()) };
        let state = make_state_with_parts(
            Arc::new(Mutex::new(provider)),
            Arc::new(ToolRegistry::new()),
            Arc::new(McpClientManager::new()),
        );
        let sid = session_with_user_message(&state, "hi").await;
        let before = state.session_manager.get_messages(&sid).await.unwrap().len();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let err = AcpServer::run_tool_calling_loop(state.clone(), &sid, None, Some(tx), None, None)
            .await
            .unwrap_err();
        assert_eq!(
            matches!(
                err,
                AcpServerError::ProviderError(DriftProviderError::ProviderRefusal { .. })
            ),
            refused
        );
        assert_eq!(state.session_manager.get_messages(&sid).await.unwrap().len(), before);
        let session = state.session_manager.get_session(&sid).await.unwrap();
        assert_eq!(session.token_usage.input_tokens, 55);
        assert_eq!(session.token_usage.cache_read_tokens, 400701);
        let notification = rx.try_recv().unwrap();
        assert!(matches!(notification.update, SessionUpdate::UsageUpdate(_)));
        assert!(rx.try_recv().is_err());
    }
}

/// A provider failure must reach the turn caller with its concrete message
/// intact — the chat REPL prints it and the ACP handler forwards it to the
/// client, so any rewriting here would hide the actual cause from the user.
#[tokio::test]
async fn provider_error_propagates_verbatim() {
    let concrete = "the model endpoint rejected the request: unknown field `foo`";
    let mut q = std::collections::VecDeque::new();
    q.push_back(Err(DriftProviderError::InitializationError(concrete.to_string())));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };

    let session_manager = SessionManager::new();
    let session = session_manager.create_session("t".to_string()).await;
    let sid = session.id;
    session_manager.add_message(&sid, Message::User("hi".into())).await.unwrap();
    let state = ServerState {
        resolved_path: None,
        provider_config: None,
        provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
            as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
        tool_registry: std::sync::Arc::new(ToolRegistry::new()),
        mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
        session_manager: session_manager.clone(),
        acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
        workflow_definition: None,
        preload_session_id: None,
        stream: false,
        compaction: CompactionConfig {
            enabled: false,
            keep_recent_messages: 2,
            max_rounds: 2,
            ..Default::default()
        },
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
        provider_overrides: Default::default(),
        config: std::sync::Arc::new(crate::config::DriftConfig::default()),
    };

    let err = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None)
        .await
        .expect_err("provider failure must end the turn with an error");
    let msg = err.to_string();
    assert!(msg.contains(concrete), "concrete cause must survive, got: {msg}");

    // A failed turn must not leave a half-written assistant message behind.
    let messages = session_manager.get_messages(&sid).await.unwrap();
    assert!(
        !messages.iter().any(|m| matches!(m, Message::Assistant(_))),
        "no assistant message may be recorded for a failed turn"
    );
}

/// The tool list already carries every tool's description and schema;
/// the request must not also carry a Markdown rendering of the same
/// tools as a second system block.
#[tokio::test]
async fn a_request_describes_each_tool_once_in_the_tool_list_not_again_in_the_system_prompt() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let mock_server = MockServer::start().await;
    let recorded = bodies.clone();
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(move |req: &Request| {
            recorded.lock().unwrap().push(serde_json::from_slice(&req.body).unwrap());
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg_1",
                "model": "test-model",
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "ok"}],
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }))
        })
        .mount(&mock_server)
        .await;

    let config = DriftProviderConfig::new("anthropic-compatible", "test-model")
        .with_api_key("test-key")
        .with_base_url(mock_server.uri());
    let inner: drift_provider::SharedProvider =
        Arc::new(Mutex::new(DriftProvider::new(config).unwrap()));
    let provider = Arc::new(Mutex::new(drift_provider::HotSwapProvider::new(inner)))
        as Arc<Mutex<dyn TextGenerator>>;
    let registry = crate::build_tool_registry(&crate::config::DriftConfig::default(), None);
    let state =
        make_state_with_parts(provider, Arc::new(registry), Arc::new(McpClientManager::new()));
    let sid = DriftSessionId("tool-docs-once".into());
    state.session_manager.create_session_with_id(&sid.0, "t".into()).await;
    let prompt = AcpServer::build_default_system_prompt(&state, &sid).await;
    state.session_manager.add_message(&sid, Message::System(prompt.as_str().into())).await.unwrap();
    state.session_manager.add_message(&sid, Message::User("hello".into())).await.unwrap();
    AcpServer::run_tool_calling_loop(state.clone(), &sid, None, None, None, None)
        .await
        .expect("turn");

    let bodies = bodies.lock().unwrap();
    let body = &bodies[0];
    let tools = body["tools"].as_array().expect("tools array");
    assert!(tools.iter().any(|t| t["name"] == "file_edit"), "{body}");
    let system = body["system"].as_array().expect("system blocks");
    assert_eq!(system.len(), 1, "one system block, no tool-docs block: {system:?}");
    let text = system[0]["text"].as_str().unwrap();
    assert!(!text.contains("## Available Tools"), "tool docs duplicated into system prompt");
}
