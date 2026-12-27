use super::*;

fn overflow_err() -> DriftProviderError {
    DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
        details: "maximum context length exceeded".to_string(),
        status_code: Some(reqwest::StatusCode::BAD_REQUEST),
    })
}

#[tokio::test]
async fn compaction_recovers_and_persists_summary() {
    use aisdk::core::messages::{AssistantMessage, Message, SystemMessage, UserMessage};
    use drift_core::compaction::COMPACTION_MARKER;

    // Queue: turn fails (overflow) -> summarization OK -> retry OK.
    let mut q = std::collections::VecDeque::new();
    q.push_back(Err(overflow_err()));
    q.push_back(Ok(ok_text("SUMMARY OF EARLIER MESSAGES")));
    q.push_back(Ok(ok_text("final answer")));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };

    let session_manager = SessionManager::new();
    let session = session_manager.create_session("t".to_string()).await;
    let sid = session.id;
    for m in [
        Message::System(SystemMessage::new("sys")),
        Message::User(UserMessage::new("u1")),
        Message::Assistant(AssistantMessage::from("a1".to_string())),
        Message::User(UserMessage::new("u2")),
        Message::Assistant(AssistantMessage::from("a2".to_string())),
        Message::User(UserMessage::new("u3")),
    ] {
        session_manager.add_message(&sid, m).await.unwrap();
    }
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
            enabled: true,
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

    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "final answer");

    let after = session_manager.get_messages(&sid).await.unwrap();
    // The summary carries a detectable marker so future turns can recognize it.
    assert!(
        after
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER))),
        "a detectable summary message must be present"
    );
    // Compaction drops the summarized originals from persisted history.
    let originals_gone = !after.iter().any(|m| {
        matches!(
            m,
            Message::User(u) if u.content == "u1" || u.content == "u2"
        )
    });
    assert!(originals_gone, "summarized originals must be dropped from history");
}

#[tokio::test]
async fn compact_once_preserves_uncompactable_message() {
    use aisdk::core::messages::{AssistantMessage, Message, SystemMessage, UserMessage};
    use drift_core::compaction::COMPACTION_MARKER;

    let mut q = std::collections::VecDeque::new();
    q.push_back(Ok(ok_text("SUMMARY OF EARLIER MESSAGES")));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };

    let session_manager = SessionManager::new();
    let session = session_manager.create_session("t".to_string()).await;
    let sid = session.id;
    for m in [
        Message::System(SystemMessage::new("sys")),
        Message::User(UserMessage::new("u1")),
        Message::Assistant(AssistantMessage::from("a1".to_string())),
        Message::User(UserMessage::new("u2")),
        Message::Assistant(AssistantMessage::from("a2".to_string())),
        Message::User(UserMessage::new("u3")),
        Message::Assistant(AssistantMessage::from("a3".to_string())),
    ] {
        session_manager.add_message(&sid, m).await.unwrap();
    }
    // Protect the "a1" assistant message at absolute index 2.
    session_manager.set_message_compactable(&sid, 2, false).await.unwrap();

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
            enabled: true,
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

    let n = AcpServer::compact_once(&state, &sid, 2, &None).await.unwrap();
    assert!(n > 0, "expected some messages to be summarized");

    let after = session_manager.get_messages(&sid).await.unwrap();
    // The protected middle message survives verbatim.
    assert!(
        after.iter().any(|m| matches!(m, Message::Assistant(a)
                if matches!(&a.content, LanguageModelResponseContentType::Text(t) if t == "a1"))),
        "protected message must survive compaction"
    );
    // A detectable summary marker replaces the summarized originals.
    assert!(
        after
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER))),
        "a detectable summary message must be present"
    );
    // Other summarized middle originals are gone.
    assert!(
        !after
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.content == "u1" || u.content == "u2")),
        "summarized originals must be dropped"
    );
}

#[tokio::test(start_paused = true)]
async fn compact_once_preserves_a_message_appended_during_summarization() {
    // Reproduces the bug this test guards against: a message appended
    // to the session (e.g. a concurrent web_crawl completion, which runs
    // outside any turn and thus outside the turn lock) while
    // `compact_once`'s summarization call to the LLM is still in flight
    // must survive, not be silently dropped by an overwrite based on the
    // pre-summarization snapshot.
    use aisdk::core::messages::{AssistantMessage, Message, SystemMessage, UserMessage};
    use drift_core::compaction::COMPACTION_MARKER;

    let mut q = std::collections::VecDeque::new();
    q.push_back((Duration::from_secs(5), Ok(ok_text("SUMMARY OF EARLIER MESSAGES"))));
    let provider = DelayedQueueProvider { results: std::sync::Mutex::new(q) };

    let session_manager = SessionManager::new();
    let session = session_manager.create_session("t".to_string()).await;
    let sid = session.id;
    for m in [
        Message::System(SystemMessage::new("sys")),
        Message::User(UserMessage::new("u1")),
        Message::Assistant(AssistantMessage::from("a1".to_string())),
        Message::User(UserMessage::new("u2")),
        Message::Assistant(AssistantMessage::from("a2".to_string())),
        Message::User(UserMessage::new("u3")),
    ] {
        session_manager.add_message(&sid, m).await.unwrap();
    }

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
            enabled: true,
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

    let compact_sid = sid.clone();
    let compact_handle = tokio::spawn(async move {
        AcpServer::compact_once(&state, &compact_sid, 2, &None).await.unwrap()
    });

    // Let the summarization call start (and register its virtual-time
    // sleep) before injecting the concurrent append.
    tokio::task::yield_now().await;
    session_manager
        .add_message(&sid, Message::User(UserMessage::new("concurrent-during-summarize")))
        .await
        .unwrap();

    // Advance virtual time so the provider's 5s delay resolves.
    tokio::time::advance(Duration::from_secs(6)).await;
    let n = compact_handle.await.unwrap();
    assert!(n > 0, "expected some messages to be summarized");

    let after = session_manager.get_messages(&sid).await.unwrap();
    assert!(
        after
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.content == "concurrent-during-summarize")),
        "a message appended during summarization must survive, not be silently dropped: {after:?}"
    );
    assert!(
        after
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER))),
        "a detectable summary message must still be present"
    );
}

#[tokio::test]
async fn disabled_compaction_surfaces_overflow_error() {
    use aisdk::core::messages::{Message, SystemMessage, UserMessage};
    let mut q = std::collections::VecDeque::new();
    q.push_back(Err(overflow_err()));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };

    let session_manager = SessionManager::new();
    let session = session_manager.create_session("t".to_string()).await;
    let sid = session.id;
    session_manager.add_message(&sid, Message::System(SystemMessage::new("sys"))).await.unwrap();
    session_manager.add_message(&sid, Message::User(UserMessage::new("u1"))).await.unwrap();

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
            keep_recent_messages: 8,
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

    let res = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await;
    assert!(res.is_err(), "disabled compaction must surface the overflow error");
}

#[tokio::test]
async fn proactive_compaction_triggers_above_threshold() {
    use drift_core::compaction::COMPACTION_MARKER;

    // Queue: proactive compact_once's summarization call, then the turn's
    // provider call (which runs after the pre-check has already compacted).
    let mut q = std::collections::VecDeque::new();
    q.push_back(Ok(ok_text("SUMMARY OF EARLIER MESSAGES")));
    q.push_back(Ok(ok_text("final answer")));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };

    let compaction = CompactionConfig {
        max_context_tokens: None,
        enabled: true,
        keep_recent_messages: 1,
        max_rounds: 2,
        auto_compact: true,
        auto_compact_threshold: 0.9,
        auto_compact_warn_threshold: 0.7,
        summary_style: crate::config::SummaryStyle::Prose,
    };
    // context_window=100, last_context_tokens=95 -> ratio 0.95 >= 0.9.
    let (state, sid) = state_with_context_usage(provider, compaction, 100, 95).await;
    let session_manager = state.session_manager.clone();

    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "final answer");

    let after = session_manager.get_messages(&sid).await.unwrap();
    assert!(
        after
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER))),
        "proactive compaction must have run and left a detectable summary"
    );
}

fn prose_compaction(max_context_tokens: Option<u64>) -> CompactionConfig {
    CompactionConfig {
        max_context_tokens,
        enabled: true,
        keep_recent_messages: 1,
        max_rounds: 2,
        auto_compact: true,
        auto_compact_threshold: 0.9,
        auto_compact_warn_threshold: 0.7,
        summary_style: crate::config::SummaryStyle::Prose,
    }
}

#[tokio::test]
async fn a_working_context_budget_compacts_long_before_a_huge_window_fills() {
    use drift_core::compaction::COMPACTION_MARKER;
    let compacted = |msgs: &[Message]| {
        msgs.iter()
            .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER)))
    };
    let queue = || {
        let mut q = std::collections::VecDeque::new();
        q.push_back(Ok(ok_text("SUMMARY")));
        q.push_back(Ok(ok_text("final answer")));
        QueueProvider { results: std::sync::Mutex::new(q) }
    };

    // 95 tokens of a 10_000-token window is 1%: nothing to do without a budget ...
    let (state, sid) = state_with_context_usage(queue(), prose_compaction(None), 10_000, 95).await;
    let manager = state.session_manager.clone();
    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "SUMMARY", "no compaction ran, so the first reply is the answer");
    assert!(!compacted(&manager.get_messages(&sid).await.unwrap()));

    // ... but 95 of a 100-token working budget is 95%, so it compacts first.
    let (state, sid) =
        state_with_context_usage(queue(), prose_compaction(Some(100)), 10_000, 95).await;
    let manager = state.session_manager.clone();
    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "final answer");
    assert!(compacted(&manager.get_messages(&sid).await.unwrap()));
}

fn calls_a_missing_tool() -> GenerateResponse {
    GenerateResponse {
        tool_calls: vec![ToolCall {
            name: "no_such_tool".into(),
            arguments: serde_json::json!({}),
            id: Some("c".into()),
        }],
        ..Default::default()
    }
}

#[tokio::test]
async fn a_runaway_tool_loop_stops_at_the_per_turn_model_call_budget() {
    // Exactly three responses are queued: a fourth model call would panic on the empty queue.
    let queue = (0..3).map(|_| Ok(calls_a_missing_tool())).collect();
    let provider = QueueProvider { results: std::sync::Mutex::new(queue) };
    let (mut state, sid) = state_with_context_usage(provider, prose_compaction(None), 0, 0).await;
    state.max_generations_per_turn = Some(3);

    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert!(out.contains("Paused after 3 model calls"), "{out}");
    assert!(out.contains("max_generations_per_turn"), "tells the user how to lift it: {out}");
}

#[tokio::test]
async fn the_per_turn_budget_does_not_cut_a_turn_that_finishes_within_it() {
    let mut queue: std::collections::VecDeque<_> =
        (0..2).map(|_| Ok(calls_a_missing_tool())).collect();
    queue.push_back(Ok(ok_text("done")));
    let provider = QueueProvider { results: std::sync::Mutex::new(queue) };
    let (mut state, sid) = state_with_context_usage(provider, prose_compaction(None), 0, 0).await;
    state.max_generations_per_turn = Some(3);
    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "done");
}

#[tokio::test]
async fn no_budget_means_the_loop_is_not_limited() {
    let mut queue: std::collections::VecDeque<_> =
        (0..200).map(|_| Ok(calls_a_missing_tool())).collect();
    queue.push_back(Ok(ok_text("done")));
    let provider = QueueProvider { results: std::sync::Mutex::new(queue) };
    let (state, sid) = state_with_context_usage(provider, prose_compaction(None), 0, 0).await;
    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "done");
}

#[tokio::test]
async fn proactive_compaction_below_threshold_does_not_mutate_history() {
    let mut q = std::collections::VecDeque::new();
    q.push_back(Ok(ok_text("final answer")));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };

    let compaction = CompactionConfig {
        max_context_tokens: None,
        enabled: true,
        keep_recent_messages: 1,
        max_rounds: 2,
        auto_compact: true,
        auto_compact_threshold: 0.9,
        auto_compact_warn_threshold: 0.7,
        summary_style: crate::config::SummaryStyle::Prose,
    };
    // ratio 0.5 -- below both thresholds.
    let (state, sid) = state_with_context_usage(provider, compaction, 100, 50).await;
    let session_manager = state.session_manager.clone();

    let before = session_manager.get_messages(&sid).await.unwrap().len();
    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "final answer");

    let after_count = session_manager.get_messages(&sid).await.unwrap();
    // history grows by exactly the new user+assistant turn message(s);
    // no summary marker should appear.
    assert!(
            !after_count
                .iter()
                .any(|m| matches!(m, Message::User(u) if u.content.starts_with(drift_core::compaction::COMPACTION_MARKER))),
            "no proactive compaction should occur below the warn threshold"
        );
    assert!(before <= after_count.len());
}

#[tokio::test]
async fn proactive_compaction_disabled_via_auto_compact_flag() {
    let mut q = std::collections::VecDeque::new();
    q.push_back(Ok(ok_text("final answer")));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };

    let compaction = CompactionConfig {
        max_context_tokens: None,
        enabled: true,
        keep_recent_messages: 1,
        max_rounds: 2,
        auto_compact: false, // disabled
        auto_compact_threshold: 0.9,
        auto_compact_warn_threshold: 0.7,
        summary_style: crate::config::SummaryStyle::Prose,
    };
    // ratio 0.99 -- would trigger if auto_compact were enabled.
    let (state, sid) = state_with_context_usage(provider, compaction, 100, 99).await;
    let session_manager = state.session_manager.clone();

    AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();

    let after = session_manager.get_messages(&sid).await.unwrap();
    assert!(
            !after
                .iter()
                .any(|m| matches!(m, Message::User(u) if u.content.starts_with(drift_core::compaction::COMPACTION_MARKER))),
            "auto_compact: false must disable the proactive check"
        );
}

#[tokio::test]
async fn context_warning_notice_emitted_in_warn_band() {
    let mut q = std::collections::VecDeque::new();
    q.push_back(Ok(ok_text("final answer")));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };

    let compaction = CompactionConfig {
        max_context_tokens: None,
        enabled: true,
        keep_recent_messages: 1,
        max_rounds: 2,
        auto_compact: true,
        auto_compact_threshold: 0.9,
        auto_compact_warn_threshold: 0.7,
        summary_style: crate::config::SummaryStyle::Prose,
    };
    // ratio 0.8 -- inside the warn band, below the compact threshold.
    let (state, sid) = state_with_context_usage(provider, compaction, 100, 80).await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionNotification>();
    AcpServer::run_tool_calling_loop(state, &sid, None, Some(tx), None, None).await.unwrap();

    let texts = drain_thought_texts(&mut rx);
    assert!(
        texts.iter().any(|t| t.contains("context usage")),
        "expected an advisory context-usage notice, got: {texts:?}"
    );
}

#[test]
fn structured_summary_prompt_contains_fixed_sections() {
    use aisdk::core::messages::{Message, UserMessage};
    let msgs = vec![Message::User(UserMessage::new("hi"))];
    let prompt = AcpServer::build_summary_prompt(&msgs, crate::config::SummaryStyle::Structured);
    let system_text = prompt
        .iter()
        .find_map(|m| match m {
            Message::System(s) => Some(s.content.clone()),
            _ => None,
        })
        .expect("structured prompt must include a system instruction");
    assert!(system_text.contains("Primary Request and Intent"));
    assert!(system_text.contains("Pending Tasks"));
    assert!(system_text.contains("Current Work and Next Step"));
}

#[test]
fn prose_summary_prompt_omits_structured_sections() {
    use aisdk::core::messages::{Message, UserMessage};
    let msgs = vec![Message::User(UserMessage::new("hi"))];
    let prompt = AcpServer::build_summary_prompt(&msgs, crate::config::SummaryStyle::Prose);
    let system_text = prompt
        .iter()
        .find_map(|m| match m {
            Message::System(s) => Some(s.content.clone()),
            _ => None,
        })
        .expect("prose prompt must include a system instruction");
    assert!(!system_text.contains("Primary Request and Intent"));
    assert!(system_text.contains("plain prose"));
}

#[tokio::test]
async fn compact_tool_call_is_intercepted_and_summarizes() {
    use aisdk::core::messages::{AssistantMessage, Message, SystemMessage, UserMessage};
    use drift_core::compaction::COMPACTION_MARKER;
    use drift_provider::{GenerateResponse, ToolCall, ToolResult};

    // Queue (popped in order across with_tools + generate_text):
    //   1. turn returns a `compact` tool call (+ aisdk placeholder result),
    //   2. summarization call inside compact_once,
    //   3. final turn returns text "done".
    let mut q = std::collections::VecDeque::new();
    q.push_back(Ok(GenerateResponse {
        provider_replay: None,
        text: String::new(),
        tool_calls: vec![ToolCall {
            name: drift_tools::COMPACT_TOOL_NAME.into(),
            arguments: serde_json::json!({}),
            id: Some("c1".into()),
        }],
        tool_results: vec![ToolResult {
            name: drift_tools::COMPACT_TOOL_NAME.into(),
            content: serde_json::json!({ "note": "intercepted" }),
            is_error: false,
            id: Some("c1".into()),
        }],
        is_finished: false,
        truncated: false,
        reasoning_content: None,
        usage: None,
        model_used: None,
    }));
    q.push_back(Ok(ok_text("SUMMARY OF EARLIER MESSAGES")));
    q.push_back(Ok(ok_text("done")));
    let provider = QueueProvider { results: std::sync::Mutex::new(q) };

    let session_manager = SessionManager::new();
    let session = session_manager.create_session("t".to_string()).await;
    let sid = session.id;
    for m in [
        Message::System(SystemMessage::new("sys")),
        Message::User(UserMessage::new("u1")),
        Message::Assistant(AssistantMessage::from("a1".to_string())),
        Message::User(UserMessage::new("u2")),
        Message::Assistant(AssistantMessage::from("a2".to_string())),
        Message::User(UserMessage::new("u3")),
    ] {
        session_manager.add_message(&sid, m).await.unwrap();
    }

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
        // Compaction config is irrelevant to the tool's availability, but
        // `keep_recent_messages` bounds how much the tool keeps verbatim.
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

    let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
    assert_eq!(out, "done");

    let after = session_manager.get_messages(&sid).await.unwrap();
    // The LLM-invoked compaction persisted a detectable summary...
    assert!(
        after
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER))),
        "a detectable summary message must be present after the compact tool ran"
    );
    // ...and dropped the summarized originals.
    let originals_gone = !after
        .iter()
        .any(|m| matches!(m, Message::User(u) if u.content == "u1" || u.content == "u2"));
    assert!(originals_gone, "summarized originals must be dropped from history");
}
