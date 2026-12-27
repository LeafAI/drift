use super::*;

// ========================================================================
// Tool result spill tests
// ========================================================================

struct BigOutputTool;

impl DriftTool for BigOutputTool {
    fn name(&self) -> &str {
        "big_output"
    }
    fn description(&self) -> &str {
        "returns a large payload"
    }
    fn execute(
        &self,
        _input: &Value,
        _ctx: &SessionContext,
    ) -> Result<Value, Box<dyn Error + Send + Sync>> {
        Ok(Value::String("x".repeat(20_000)))
    }
}

fn big_output_registry() -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    registry.register("big_output", BigOutputTool);
    Arc::new(registry)
}

fn spill_policy(dir: &std::path::Path, max_inline_bytes: usize) -> ToolResultSpill {
    ToolResultSpill { outputs_dir: dir.to_path_buf(), max_inline_bytes }
}

fn big_call(id: Option<&str>) -> drift_provider::ToolCall {
    drift_provider::ToolCall {
        name: "big_output".to_string(),
        arguments: json!({}),
        id: id.map(String::from),
    }
}

#[tokio::test]
async fn spill_truncates_oversized_tool_result() {
    let dir = tempfile::tempdir().unwrap();
    let outputs = dir.path().join("outputs");
    let spill = spill_policy(&outputs, 16 * 1024);
    let results = AcpServer::execute_tool_calls_inner(
        &big_output_registry(),
        None,
        &[big_call(Some("call-1"))],
        None,
        false,
        Some(&spill),
        SessionContext::test(),
        None,
        Duration::from_secs(1),
        None,
    )
    .await;

    assert_eq!(results.len(), 1);
    let r = &results[0];
    assert!(!r.is_error);
    assert_eq!(r.name, "big_output");
    assert_eq!(r.id, Some("call-1".to_string()));
    // `"` + 20,000 x's + `"` = 20,002 serialized bytes.
    let text = r.content.as_str().expect("spilled content is pointer text");
    assert!(text.contains("Tool output too large: 20,002 bytes"), "got: {text}");
    let saved = outputs.join("call_call-1.log");
    assert!(text.contains(&saved.display().to_string()), "got: {text}");
    assert!(text.contains("file_read"), "pointer tells the agent how to read it back");
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), "x".repeat(20_000));
}

#[test]
fn an_oversized_command_output_keeps_its_head_and_tail_inline_and_saves_the_whole() {
    let dir = tempfile::tempdir().unwrap();
    let outputs = dir.path().join("outputs");
    let spill = spill_policy(&outputs, 16 * 1024);
    let log = (1..=5000).map(|i| format!("compiling thing {i}")).collect::<Vec<_>>().join("\n");
    let result = ToolResult {
        name: "shell_exec".into(),
        content: json!({"stdout": log.clone(), "stderr": "error[E0308]: mismatched types", "exit_code": 1}),
        is_error: false,
        id: Some("sh-1".into()),
    };
    let out = spill.apply(result);
    let obj = out.content.as_object().expect("trimmed result keeps its shape");
    let stdout = obj["stdout"].as_str().unwrap();
    assert!(stdout.starts_with("compiling thing 1\n"), "{stdout}");
    assert!(stdout.ends_with("compiling thing 5000"), "{stdout}");
    assert!(stdout.contains("lines omitted"));
    assert_eq!(obj["stderr"], "error[E0308]: mismatched types", "short stream untouched");
    assert_eq!(obj["exit_code"], 1);
    let note = obj["note"].as_str().unwrap();
    assert!(note.contains("Output trimmed") && note.contains("start_line/end_line"), "{note}");
    assert!(serde_json::to_string(&out.content).unwrap().len() <= 16 * 1024);
    let saved = std::fs::read_to_string(outputs.join("call_sh-1.log")).unwrap();
    assert!(saved.contains("compiling thing 2500"), "full output is on disk");
}

#[test]
fn an_oversized_result_of_unknown_shape_is_still_spilled_whole() {
    let dir = tempfile::tempdir().unwrap();
    let spill = spill_policy(&dir.path().join("outputs"), 1024);
    let result = ToolResult {
        name: "some_mcp__tool".into(),
        content: json!({"blob": "x".repeat(5000)}),
        is_error: false,
        id: Some("m-1".into()),
    };
    let out = spill.apply(result);
    let text = out.content.as_str().expect("pointer text");
    assert!(text.contains("Tool output too large"), "{text}");
    assert!(!text.contains("offset/limit"), "no reference to parameters file_read lacks");
}

#[test]
fn spill_excludes_media_from_the_size_check_and_preserves_it() {
    let dir = tempfile::tempdir().unwrap();
    let outputs = dir.path().join("outputs");
    // A budget the non-media JSON fits comfortably under, but the huge
    // `data` payload (if counted) would blow through by three orders of
    // magnitude -- proving `media` is excluded from the size check.
    let spill = spill_policy(&outputs, 256);
    let huge_media_data = "A".repeat(50_000);
    let result = ToolResult {
        name: "media_read".to_string(),
        content: json!({
            "path": "photo.png",
            "bytes": 50_000,
            "media": [{ "data": huge_media_data.clone(), "mime_type": "image/png" }],
        }),
        is_error: false,
        id: Some("call-media".to_string()),
    };

    let spilled = spill.apply(result);

    // The measured (non-media) JSON is small, so nothing should spill
    // at all: the original content survives untouched, media included.
    assert_eq!(spilled.content["path"], "photo.png");
    assert_eq!(spilled.content["media"][0]["data"], huge_media_data);
    assert!(!outputs.exists(), "nothing should have spilled to disk");
}

#[test]
fn spill_still_spills_the_text_half_when_media_is_present_and_text_is_huge() {
    let dir = tempfile::tempdir().unwrap();
    let outputs = dir.path().join("outputs");
    let spill = spill_policy(&outputs, 64);
    let media_data = "B".repeat(200);
    let result = ToolResult {
        name: "media_read".to_string(),
        content: json!({
            "huge_unrelated_field": "x".repeat(10_000),
            "media": [{ "data": media_data.clone(), "mime_type": "image/png" }],
        }),
        is_error: false,
        id: Some("call-media-2".to_string()),
    };

    let spilled = spill.apply(result);

    // Text half spilled to a pointer note, but media survives inline.
    assert_eq!(spilled.content["media"][0]["data"], media_data, "media must not be spilled");
    let note = spilled.content["note"].as_str().expect("spilled note text");
    assert!(note.contains("Tool output too large"), "got: {note}");
    assert!(
        outputs.join("call_call-media-2.log").exists(),
        "the oversized non-media text must still spill to disk"
    );
}

#[tokio::test]
async fn spill_passes_through_small_tool_result() {
    let dir = tempfile::tempdir().unwrap();
    let outputs = dir.path().join("outputs");
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let registry = Arc::new(registry);
    let calls = vec![drift_provider::ToolCall {
        name: "mock_tool".to_string(),
        arguments: json!({ "test": "value" }),
        id: Some("c".to_string()),
    }];
    let spill = spill_policy(&outputs, 16 * 1024);
    let results = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &calls,
        None,
        false,
        Some(&spill),
        SessionContext::test(),
        None,
        Duration::from_secs(1),
        None,
    )
    .await;

    assert_eq!(results[0].content, json!({ "result": "success", "input": { "test": "value" } }));
    assert!(!outputs.exists(), "nothing spilled for an under-budget result");
}

#[tokio::test]
async fn spill_respects_custom_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let outputs = dir.path().join("outputs");
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let registry = Arc::new(registry);
    let calls = vec![drift_provider::ToolCall {
        name: "mock_tool".to_string(),
        arguments: json!({}),
        id: Some("c".to_string()),
    }];
    let spill = spill_policy(&outputs, 10);
    let results = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &calls,
        None,
        false,
        Some(&spill),
        SessionContext::test(),
        None,
        Duration::from_secs(1),
        None,
    )
    .await;

    let text = results[0].content.as_str().expect("spilled at the 10-byte budget");
    assert!(text.contains("Tool output too large"), "got: {text}");
    // Object content spills as pretty JSON.
    let saved = std::fs::read_to_string(outputs.join("call_c.log")).unwrap();
    assert_eq!(
        saved,
        serde_json::to_string_pretty(&json!({ "result": "success", "input": {} })).unwrap()
    );
}

#[tokio::test]
async fn spill_keeps_original_content_when_write_fails() {
    let dir = tempfile::tempdir().unwrap();
    let outputs = dir.path().join("outputs");
    std::fs::create_dir_all(&outputs).unwrap();
    // Read-only directory: the spill write fails and the original content
    // must survive inline rather than being lost.
    let mut perms = std::fs::metadata(&outputs).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&outputs, perms).unwrap();

    let spill = spill_policy(&outputs, 16 * 1024);
    let results = AcpServer::execute_tool_calls_inner(
        &big_output_registry(),
        None,
        &[big_call(Some("call-1"))],
        None,
        false,
        Some(&spill),
        SessionContext::test(),
        None,
        Duration::from_secs(1),
        None,
    )
    .await;

    // Restore writability before asserting so tempdir cleanup can't fail.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&outputs, perms).unwrap();
    }
    #[cfg(not(unix))]
    {
        let mut perms = std::fs::metadata(&outputs).unwrap().permissions();
        perms.set_readonly(false);
        std::fs::set_permissions(&outputs, perms).unwrap();
    }

    assert_eq!(results[0].content, Value::String("x".repeat(20_000)));
}

#[tokio::test]
async fn spill_truncates_mcp_tool_result() {
    let dir = tempfile::tempdir().unwrap();
    let outputs = dir.path().join("outputs");
    let (mcp, _executed) =
        ExecutingMcpClient::new(vec![mcp_tool_info("srv__big")], Value::String("y".repeat(20_000)));
    let mcp: Arc<dyn McpClientProvider + Send + Sync> = Arc::new(mcp);
    let registry = Arc::new(ToolRegistry::new());
    let calls = vec![ToolCall {
        name: "srv__big".to_string(),
        arguments: json!({}),
        id: Some("m1".to_string()),
    }];
    let spill = spill_policy(&outputs, 16 * 1024);
    let r = AcpServer::execute_tool_calls_with_mcp(
        &registry,
        &mcp,
        &calls,
        None,
        false,
        Some(&spill),
        SessionContext::test(),
        Duration::from_secs(1),
        None,
    )
    .await;

    let text = r[0].content.as_str().expect("MCP result spilled");
    assert!(text.contains("Tool output too large: 20,002 bytes"), "got: {text}");
    assert_eq!(std::fs::read_to_string(outputs.join("call_m1.log")).unwrap(), "y".repeat(20_000));
}

#[tokio::test]
async fn spill_idless_calls_produce_unique_files() {
    let dir = tempfile::tempdir().unwrap();
    let outputs = dir.path().join("outputs");
    let spill = spill_policy(&outputs, 16 * 1024);
    let results = AcpServer::execute_tool_calls_inner(
        &big_output_registry(),
        None,
        &[big_call(None), big_call(None)],
        None,
        false,
        Some(&spill),
        SessionContext::test(),
        None,
        Duration::from_secs(1),
        None,
    )
    .await;

    assert_eq!(results.len(), 2);
    for r in &results {
        assert!(r.content.as_str().unwrap().contains("Tool output too large"));
    }
    let mut files: Vec<_> = std::fs::read_dir(&outputs)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    assert_eq!(files.len(), 2, "each id-less call spilled to its own file");
    assert_ne!(files[0], files[1]);
    for f in &files {
        assert!(f.starts_with("call_seq_"), "unexpected spill file name: {f}");
        assert_eq!(std::fs::read_to_string(outputs.join(f)).unwrap(), "x".repeat(20_000));
    }
}
