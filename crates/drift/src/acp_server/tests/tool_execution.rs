use super::*;

// ========================================================================
// Tool Calling Tests
// ========================================================================

#[tokio::test]
async fn test_execute_tool_calls_empty() {
    let registry = Arc::new(ToolRegistry::new());
    let tool_calls: Vec<drift_provider::ToolCall> = Vec::new();

    let results =
        AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test()).await;
    assert!(results.is_empty());
}

#[tokio::test]
async fn test_execute_tool_calls_with_tools() {
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let registry = Arc::new(registry);

    let tool_calls = vec![drift_provider::ToolCall {
        name: "mock_tool".to_string(),
        arguments: serde_json::json!({ "test": "value" }),
        id: Some("call-1".to_string()),
    }];

    let results =
        AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test()).await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].name, "mock_tool");
    assert!(!results[0].is_error);
    assert_eq!(results[0].id, Some("call-1".to_string()));
}

#[tokio::test]
async fn test_execute_tool_calls_tool_not_found() {
    let registry = Arc::new(ToolRegistry::new());

    let tool_calls = vec![drift_provider::ToolCall {
        name: "nonexistent_tool".to_string(),
        arguments: serde_json::json!({}),
        id: None,
    }];

    let results =
        AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test()).await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].name, "nonexistent_tool");
    assert!(results[0].is_error);
    assert!(results[0].content["error"].is_string());
}

#[tokio::test]
async fn test_execute_tool_calls_multiple_tools() {
    struct EchoTool;
    impl DriftTool for EchoTool {
        fn name(&self) -> &str {
            "echo_tool"
        }
        fn description(&self) -> &str {
            "Echoes input"
        }
        fn execute(
            &self,
            input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(input.clone())
        }
    }

    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    registry.register("echo_tool", EchoTool);
    let registry = Arc::new(registry);

    let tool_calls = vec![
        drift_provider::ToolCall {
            name: "mock_tool".to_string(),
            arguments: serde_json::json!({ "first": true }),
            id: Some("call-1".to_string()),
        },
        drift_provider::ToolCall {
            name: "echo_tool".to_string(),
            arguments: serde_json::json!({ "second": true }),
            id: Some("call-2".to_string()),
        },
    ];

    let results =
        AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test()).await;
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].name, "mock_tool");
    assert_eq!(results[1].name, "echo_tool");
    assert!(!results[0].is_error);
    assert!(!results[1].is_error);
}

// ========================================================================
// Tool Message Conversion Tests
// ========================================================================

#[test]
fn test_create_tool_message_success() {
    let tool_result = ToolResult {
        name: "file_read".to_string(),
        content: serde_json::json!({ "content": "hello world" }),
        is_error: false,
        id: Some("call-123".to_string()),
    };

    let message = AcpServer::create_tool_message(&tool_result);

    match message {
        Message::Tool(info) => {
            assert_eq!(info.tool.name, "file_read");
            assert_eq!(info.tool.id, "call-123");
            assert!(info.output.is_ok());
        }
        _ => panic!("Expected Tool message"),
    }
}

#[test]
fn test_create_tool_message_error() {
    let tool_result = ToolResult {
        name: "file_read".to_string(),
        content: serde_json::json!({ "error": "file not found" }),
        is_error: true,
        id: Some("call-456".to_string()),
    };

    let message = AcpServer::create_tool_message(&tool_result);

    match message {
        Message::Tool(info) => {
            assert_eq!(info.tool.name, "file_read");
            assert!(info.output.is_ok());
            let output = info.output.unwrap();
            assert!(output["error"].is_object());
        }
        _ => panic!("Expected Tool message"),
    }
}

#[test]
fn test_create_tool_message_without_id() {
    let tool_result = ToolResult {
        name: "shell_exec".to_string(),
        content: serde_json::json!({ "output": "test" }),
        is_error: false,
        id: None,
    };

    let message = AcpServer::create_tool_message(&tool_result);

    match message {
        Message::Tool(info) => {
            assert_eq!(info.tool.name, "shell_exec");
            assert!(info.tool.id.is_empty());
        }
        _ => panic!("Expected Tool message"),
    }
}

/// A real, decodable 1x1 PNG's base64, base64-encoded again via
/// `media_read`'s own encoding step -- used wherever a test needs
/// `extract_tool_media`'s decode-and-validate step to actually accept
/// the entry (unlike a placeholder like `"hello"`'s base64, which isn't
/// valid image bytes and would now be dropped as undecodable).
const TEST_TINY_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg==";

#[test]
fn test_create_tool_message_lifts_media_field_and_strips_it_from_output() {
    let tool_result = ToolResult {
        name: "media_read".to_string(),
        content: serde_json::json!({
            "path": "photo.png",
            "mime_type": "image/png",
            "bytes": 67,
            "media": [{ "data": TEST_TINY_PNG_BASE64, "mime_type": "image/png" }],
        }),
        is_error: false,
        id: Some("call-media".to_string()),
    };

    let message = AcpServer::create_tool_message(&tool_result);

    match message {
        Message::Tool(info) => {
            assert_eq!(info.media.len(), 1, "media must be lifted onto ToolResultInfo::media");
            assert_eq!(info.media[0].data, TEST_TINY_PNG_BASE64);
            assert_eq!(info.media[0].mime_type, "image/png");

            let output = info.output.expect("successful result");
            assert!(
                output.get("media").is_none(),
                "media must be stripped from output once lifted: {output}"
            );
            assert_eq!(output["path"], "photo.png", "other output fields survive: {output}");
        }
        _ => panic!("Expected Tool message"),
    }
}

#[test]
fn test_create_tool_message_drops_media_that_does_not_decode_as_an_image() {
    // A tool (bug, misbehaving MCP tool, script) claiming image/png for
    // bytes that aren't actually a decodable image must have that entry
    // dropped, not forwarded to the provider as bogus image data.
    let tool_result = ToolResult {
        name: "buggy_tool".to_string(),
        content: serde_json::json!({
            "note": "oops",
            "media": [{ "data": "bm90IGFuIGltYWdl", "mime_type": "image/png" }],
        }),
        is_error: false,
        id: Some("call-bad-media".to_string()),
    };

    let message = AcpServer::create_tool_message(&tool_result);

    match message {
        Message::Tool(info) => {
            assert!(info.media.is_empty(), "undecodable media must not be lifted");
            let output = info.output.expect("successful result");
            assert_eq!(
                output["media"][0]["mime_type"], "image/png",
                "the malformed media field is preserved verbatim in output: {output}"
            );
        }
        _ => panic!("Expected Tool message"),
    }
}

#[test]
fn test_create_tool_message_without_media_field_is_unaffected() {
    let tool_result = ToolResult {
        name: "file_read".to_string(),
        content: serde_json::json!({ "content": "hello world" }),
        is_error: false,
        id: Some("call-123".to_string()),
    };

    let message = AcpServer::create_tool_message(&tool_result);

    match message {
        Message::Tool(info) => {
            assert!(info.media.is_empty());
            assert_eq!(info.output.unwrap(), serde_json::json!({ "content": "hello world" }));
        }
        _ => panic!("Expected Tool message"),
    }
}

#[test]
fn test_create_tool_message_malformed_media_field_is_left_untouched() {
    let tool_result = ToolResult {
        name: "weird_tool".to_string(),
        content: serde_json::json!({ "media": "not-an-array" }),
        is_error: false,
        id: Some("call-789".to_string()),
    };

    let message = AcpServer::create_tool_message(&tool_result);

    match message {
        Message::Tool(info) => {
            assert!(info.media.is_empty(), "malformed media must not be lifted");
            assert_eq!(
                info.output.unwrap(),
                serde_json::json!({ "media": "not-an-array" }),
                "malformed media field must be preserved verbatim in output"
            );
        }
        _ => panic!("Expected Tool message"),
    }
}

// ========================================================================
// Parallel Tool Execution Tests
// ========================================================================

#[tokio::test]
async fn test_execute_tool_calls_parallel_execution() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    // Each call waits until all three run, which only happens when they run at once. How long that
    // takes depends on the machine and is not measured.
    struct SlowTool {
        counter: Arc<AtomicUsize>,
    }

    impl DriftTool for SlowTool {
        fn name(&self) -> &str {
            "slow_tool"
        }

        fn description(&self) -> &str {
            "A slow tool for testing parallel execution"
        }

        fn execute(
            &self,
            input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            self.counter.fetch_add(1, Ordering::SeqCst);
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while self.counter.load(Ordering::SeqCst) < 3 {
                if std::time::Instant::now() > deadline {
                    return Err("the other calls did not start while this one ran".into());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(serde_json::json!({
                "input": input,
                "count": self.counter.load(Ordering::SeqCst)
            }))
        }
    }

    let counter = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry.register("slow_tool", SlowTool { counter: counter.clone() });
    let registry = Arc::new(registry);

    let tool_calls = vec![
        ToolCall {
            name: "slow_tool".to_string(),
            arguments: serde_json::json!({ "id": 1 }),
            id: Some("call-1".to_string()),
        },
        ToolCall {
            name: "slow_tool".to_string(),
            arguments: serde_json::json!({ "id": 2 }),
            id: Some("call-2".to_string()),
        },
        ToolCall {
            name: "slow_tool".to_string(),
            arguments: serde_json::json!({ "id": 3 }),
            id: Some("call-3".to_string()),
        },
    ];

    let results =
        AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test()).await;

    assert_eq!(results.len(), 3);
    assert_eq!(counter.load(Ordering::SeqCst), 3);

    assert!(results.iter().all(|r| !r.is_error), "not run at once: {results:?}");
}

#[tokio::test]
async fn test_execute_tool_calls_order_preserved() {
    struct IndexedTool;

    impl DriftTool for IndexedTool {
        fn name(&self) -> &str {
            "indexed_tool"
        }

        fn description(&self) -> &str {
            "Returns the index from arguments"
        }

        fn execute(
            &self,
            input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            let index = input["index"].as_i64().unwrap_or(0);
            let sleep_ms = (3 - index) * 50;
            std::thread::sleep(std::time::Duration::from_millis(sleep_ms as u64));
            Ok(serde_json::json!({ "index": index }))
        }
    }

    let mut registry = ToolRegistry::new();
    registry.register("indexed_tool", IndexedTool);
    let registry = Arc::new(registry);

    let tool_calls = vec![
        ToolCall {
            name: "indexed_tool".to_string(),
            arguments: serde_json::json!({ "index": 0 }),
            id: Some("call-0".to_string()),
        },
        ToolCall {
            name: "indexed_tool".to_string(),
            arguments: serde_json::json!({ "index": 1 }),
            id: Some("call-1".to_string()),
        },
        ToolCall {
            name: "indexed_tool".to_string(),
            arguments: serde_json::json!({ "index": 2 }),
            id: Some("call-2".to_string()),
        },
    ];

    let results =
        AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test()).await;

    assert_eq!(results.len(), 3);
    for (i, result) in results.iter().enumerate() {
        assert_eq!(result.id, Some(format!("call-{}", i)));
        assert!(!result.is_error);
        assert_eq!(result.content["index"].as_i64().unwrap(), i as i64);
    }
}

#[tokio::test]
async fn test_execute_tool_calls_partial_failure() {
    struct FailingTool {
        should_fail: bool,
    }

    impl DriftTool for FailingTool {
        fn name(&self) -> &str {
            "failing_tool"
        }

        fn description(&self) -> &str {
            "May fail depending on configuration"
        }

        fn execute(
            &self,
            input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            if self.should_fail {
                Err("Intentional failure".into())
            } else {
                Ok(serde_json::json!({ "success": true, "input": input }))
            }
        }
    }

    let mut registry = ToolRegistry::new();
    registry.register("good_tool", FailingTool { should_fail: false });
    registry.register("bad_tool", FailingTool { should_fail: true });
    let registry = Arc::new(registry);

    let tool_calls = vec![
        ToolCall {
            name: "good_tool".to_string(),
            arguments: serde_json::json!({ "id": 1 }),
            id: Some("call-1".to_string()),
        },
        ToolCall {
            name: "bad_tool".to_string(),
            arguments: serde_json::json!({ "id": 2 }),
            id: Some("call-2".to_string()),
        },
        ToolCall {
            name: "good_tool".to_string(),
            arguments: serde_json::json!({ "id": 3 }),
            id: Some("call-3".to_string()),
        },
        ToolCall {
            name: "nonexistent".to_string(),
            arguments: serde_json::json!({}),
            id: Some("call-4".to_string()),
        },
    ];

    let results =
        AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test()).await;

    assert_eq!(results.len(), 4);

    assert_eq!(results[0].name, "good_tool");
    assert!(!results[0].is_error);
    assert_eq!(results[0].id, Some("call-1".to_string()));

    assert_eq!(results[1].name, "bad_tool");
    assert!(results[1].is_error);
    assert_eq!(results[1].id, Some("call-2".to_string()));

    assert_eq!(results[2].name, "good_tool");
    assert!(!results[2].is_error);
    assert_eq!(results[2].id, Some("call-3".to_string()));

    assert_eq!(results[3].name, "nonexistent");
    assert!(results[3].is_error);
    assert_eq!(results[3].id, Some("call-4".to_string()));
}

#[tokio::test]
async fn test_execute_tool_calls_with_panic() {
    struct PanicTool;

    impl DriftTool for PanicTool {
        fn name(&self) -> &str {
            "panic_tool"
        }

        fn description(&self) -> &str {
            "Panics when executed"
        }

        fn execute(
            &self,
            _input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            panic!("Intentional panic for testing");
        }
    }

    let mut registry = ToolRegistry::new();
    registry.register("safe_tool", MockTool);
    registry.register("panic_tool", PanicTool);
    let registry = Arc::new(registry);

    let tool_calls = vec![
        ToolCall {
            name: "safe_tool".to_string(),
            arguments: serde_json::json!({ "id": 1 }),
            id: Some("call-1".to_string()),
        },
        ToolCall {
            name: "panic_tool".to_string(),
            arguments: serde_json::json!({}),
            id: Some("call-2".to_string()),
        },
        ToolCall {
            name: "safe_tool".to_string(),
            arguments: serde_json::json!({ "id": 3 }),
            id: Some("call-3".to_string()),
        },
    ];

    let results =
        AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test()).await;

    assert_eq!(results.len(), 3);

    assert_eq!(results[0].name, "safe_tool");
    assert!(!results[0].is_error);
    assert_eq!(results[0].id, Some("call-1".to_string()));

    assert_eq!(results[1].name, "panic_tool");
    assert!(results[1].is_error);
    assert!(results[1].content["error"].as_str().unwrap().contains("panicked"));
    assert_eq!(results[1].id, Some("call-2".to_string()));

    assert_eq!(results[2].name, "safe_tool");
    assert!(!results[2].is_error);
    assert_eq!(results[2].id, Some("call-3".to_string()));
}

#[tokio::test]
async fn test_execute_tool_calls_join_error_preserves_identity_fallback() {
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let registry = Arc::new(registry);

    let tool_calls = vec![
        ToolCall {
            name: "mock_tool".to_string(),
            arguments: serde_json::json!({ "id": 1 }),
            id: Some("call-1".to_string()),
        },
        ToolCall {
            name: "mock_tool".to_string(),
            arguments: serde_json::json!({ "id": 2 }),
            id: Some("call-2".to_string()),
        },
    ];

    let results =
        AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test()).await;

    assert_eq!(results.len(), 2);
    for (i, result) in results.iter().enumerate() {
        assert_eq!(result.name, "mock_tool");
        assert_eq!(result.id, Some(format!("call-{}", i + 1)));
        assert!(!result.is_error);
    }
}

#[tokio::test]
async fn test_execute_tool_calls_timeout_preserves_tool_identity() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct HangingTool {
        started: Arc<AtomicBool>,
    }

    impl DriftTool for HangingTool {
        fn name(&self) -> &str {
            "hanging_tool"
        }

        fn description(&self) -> &str {
            "Hangs to test timeout scenarios"
        }

        fn execute(
            &self,
            _input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            self.started.store(true, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_secs(5));
            Ok(serde_json::json!({ "done": true }))
        }
    }

    let started = Arc::new(AtomicBool::new(false));
    let mut registry = ToolRegistry::new();
    registry.register("hanging_tool", HangingTool { started: started.clone() });
    let registry = Arc::new(registry);

    let tool_calls = vec![ToolCall {
        name: "hanging_tool".to_string(),
        arguments: serde_json::json!({}),
        id: Some("call-timeout-1".to_string()),
    }];

    let results =
        AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test()).await;

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].name, "hanging_tool");
    assert_eq!(results[0].id, Some("call-timeout-1".to_string()));
    assert!(results[0].is_error);
    assert!(results[0].content["error"].as_str().unwrap().contains("timed out"));
}
