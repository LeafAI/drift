use super::*;

// ========================================================================
// schedule_wakeup tests
// ========================================================================

#[test]
fn parse_schedule_wakeup_validates_delay_range() {
    let too_low = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "delay_seconds": 30.0,
        "reason": "test",
        "prompt": "test"
    }));
    assert!(too_low.is_err(), "delay < 60 should fail");
    assert!(too_low.unwrap_err().contains("between 60 and 86400"));

    let too_high = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "delay_seconds": 90000.0,
        "reason": "test",
        "prompt": "test"
    }));
    assert!(too_high.is_err(), "delay > 86400 should fail");
    assert!(too_high.unwrap_err().contains("between 60 and 86400"));

    let ok = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "delay_seconds": 300.0,
        "reason": "test",
        "prompt": "test"
    }));
    assert!(ok.is_ok(), "delay within [60, 86400] should succeed");

    let one_day = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "delay_seconds": 86400.0,
        "reason": "test",
        "prompt": "test"
    }));
    assert!(one_day.is_ok(), "delay of exactly 86400 (1 day) should succeed");
}

#[test]
fn parse_schedule_wakeup_requires_reason_and_prompt() {
    let missing_reason = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "delay_seconds": 300.0,
        "prompt": "test"
    }));
    assert!(missing_reason.is_err());
    assert!(missing_reason.unwrap_err().to_lowercase().contains("reason"));

    let missing_prompt = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "delay_seconds": 300.0,
        "reason": "test"
    }));
    assert!(missing_prompt.is_err());
    assert!(missing_prompt.unwrap_err().to_lowercase().contains("prompt"));

    let empty_prompt = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "delay_seconds": 300.0,
        "reason": "test",
        "prompt": ""
    }));
    assert!(empty_prompt.is_err(), "empty prompt should be rejected like a missing one");
}

#[test]
fn parse_schedule_wakeup_defaults_recurring_to_false() {
    let wakeup = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "delay_seconds": 300.0,
        "reason": "test",
        "prompt": "do something"
    }))
    .unwrap();
    assert!(!wakeup.recurring);

    let recurring = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "delay_seconds": 300.0,
        "reason": "test",
        "prompt": "do something",
        "recurring": true
    }))
    .unwrap();
    assert!(recurring.recurring);
}

#[test]
fn parse_schedule_wakeup_requires_exactly_one_of_delay_or_wakeup_at() {
    let neither = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "reason": "test",
        "prompt": "test"
    }));
    assert!(neither.is_err());
    assert!(neither.unwrap_err().contains("one of delay_seconds or wakeup_at is required"));

    let both = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "delay_seconds": 300.0,
        "wakeup_at": (chrono::Utc::now() + chrono::Duration::minutes(10)).to_rfc3339(),
        "reason": "test",
        "prompt": "test"
    }));
    assert!(both.is_err());
    assert!(both.unwrap_err().contains("not both"));
}

#[test]
fn parse_schedule_wakeup_accepts_valid_wakeup_at() {
    let target = chrono::Utc::now() + chrono::Duration::minutes(10);
    let parsed = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "wakeup_at": target.to_rfc3339(),
        "reason": "test",
        "prompt": "do something"
    }))
    .expect("valid future wakeup_at must parse");
    // ~10 minutes = 600s; allow slack for test execution time.
    assert!(
        (595.0..=600.0).contains(&parsed.delay_seconds),
        "delay_seconds should be derived from wakeup_at, got {}",
        parsed.delay_seconds
    );
    assert!(matches!(parsed.interval, WakeupInterval::FixedInterval(_)));
}

#[test]
fn parse_schedule_wakeup_rejects_wakeup_at_too_soon_or_in_the_past() {
    let too_soon = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "wakeup_at": (chrono::Utc::now() + chrono::Duration::seconds(10)).to_rfc3339(),
        "reason": "test",
        "prompt": "test"
    }));
    assert!(too_soon.is_err());
    assert!(too_soon.unwrap_err().contains("at least 60 seconds in the future"));

    let in_the_past = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "wakeup_at": (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339(),
        "reason": "test",
        "prompt": "test"
    }));
    assert!(in_the_past.is_err(), "a past timestamp must be rejected");
}

#[test]
fn parse_schedule_wakeup_rejects_malformed_wakeup_at() {
    let bad = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "wakeup_at": "not-a-timestamp",
        "reason": "test",
        "prompt": "test"
    }));
    assert!(bad.is_err());
    assert!(bad.unwrap_err().contains("RFC 3339"));
}

#[test]
fn parse_schedule_wakeup_accepts_wakeup_at_with_no_upper_bound() {
    // delay_seconds caps at 86400 (1 day); wakeup_at must not.
    let far_future = chrono::Utc::now() + chrono::Duration::days(30);
    let parsed = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "wakeup_at": far_future.to_rfc3339(),
        "reason": "test",
        "prompt": "next month reminder"
    }));
    assert!(parsed.is_ok(), "wakeup_at 30 days out must be accepted: {parsed:?}");
}

#[test]
fn rescheduled_delay_wakeup_is_unchanged() {
    let original = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "delay_seconds": 300.0,
        "reason": "test",
        "prompt": "poll",
        "recurring": true
    }))
    .unwrap();
    let next = original.rescheduled();
    assert_eq!(next.delay_seconds, 300.0);
    assert!(matches!(next.interval, WakeupInterval::Delay));
}

#[test]
fn rescheduled_fixed_interval_wakeup_recomputes_from_the_original_gap() {
    // wakeup_at 10 minutes out -> interval is ~600s. Rescheduling (as if
    // called right at fire time) must reproduce ~600s again, not drift.
    let target = chrono::Utc::now() + chrono::Duration::minutes(10);
    let original = AcpServer::parse_schedule_wakeup(&serde_json::json!({
        "wakeup_at": target.to_rfc3339(),
        "reason": "test",
        "prompt": "every 10 minutes",
        "recurring": true
    }))
    .unwrap();
    let next = original.rescheduled();
    assert!(
        (595.0..=600.0).contains(&next.delay_seconds),
        "rescheduled delay should reproduce the original ~600s interval, got {}",
        next.delay_seconds
    );
    assert!(matches!(next.interval, WakeupInterval::FixedInterval(_)));
}

#[tokio::test]
async fn schedule_wakeup_special_tool_returns_scheduled_immediately_without_blocking() {
    // Calling schedule_wakeup must return right away (the wait happens in
    // a detached background task) — the special-tool call itself must not
    // block for anywhere near the configured delay.
    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::SCHEDULE_WAKEUP_TOOL_NAME.to_string(),
        arguments: serde_json::json!({
            "delay_seconds": 3600.0,
            "reason": "long fallback",
            "prompt": "resume the loop"
        }),
    };
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
    let session_manager = make_session_manager();
    let session = session_manager.create_session("t".to_string()).await;
    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
        session_manager: session_manager.clone(),
        acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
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

    let start = std::time::Instant::now();
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    let elapsed = start.elapsed();

    assert!(!result.is_error, "scheduling must succeed: {:?}", result.content);
    assert_eq!(result.content["scheduled"], true);
    assert_eq!(result.content["delay_seconds"], 3600.0);
    assert!(
        elapsed < Duration::from_secs(1),
        "execute_special_tool must return immediately, took {elapsed:?}"
    );
}

#[tokio::test]
async fn schedule_wakeup_special_tool_accepts_wakeup_at() {
    // End-to-end through execute_special_tool (not just parse_schedule_wakeup
    // directly): a wakeup_at call must be accepted, scheduled immediately
    // (same as delay_seconds), and its reported delay_seconds derived from
    // the timestamp.
    let target = chrono::Utc::now() + chrono::Duration::minutes(30);
    let tc = drift_provider::ToolCall {
        id: Some("call-1".into()),
        name: drift_tools::SCHEDULE_WAKEUP_TOOL_NAME.to_string(),
        arguments: serde_json::json!({
            "wakeup_at": target.to_rfc3339(),
            "reason": "specific time reminder",
            "prompt": "resume the loop"
        }),
    };
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
    let session_manager = make_session_manager();
    let session = session_manager.create_session("t".to_string()).await;
    let state = ServerState {
        provider_config: None,
        provider,
        tool_registry: Arc::new(ToolRegistry::new()),
        mcp_client_manager: Arc::new(McpClientManager::new()),
        session_manager: session_manager.clone(),
        acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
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

    let start = std::time::Instant::now();
    let result =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    let elapsed = start.elapsed();

    assert!(!result.is_error, "scheduling via wakeup_at must succeed: {:?}", result.content);
    assert_eq!(result.content["scheduled"], true);
    let reported_delay =
        result.content["delay_seconds"].as_f64().expect("delay_seconds must be a number");
    assert!(
        (1795.0..=1800.0).contains(&reported_delay),
        "delay_seconds should be derived from wakeup_at (~1800s), got {reported_delay}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "execute_special_tool must return immediately, took {elapsed:?}"
    );
}
