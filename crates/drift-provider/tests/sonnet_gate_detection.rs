//! E2E test: detect the minimum body size required for Sonnet-5 access
//! via OAuth bearer tokens, using drift's actual tool definitions.
//!
//! Run with:
//!   ANTHROPIC_NATIVE_TEST_TOKEN=sk-ant-oat01-... cargo test --test sonnet_gate_detection -- --ignored --nocapture

use serde::Serialize;
use std::env;

const BETA: &str = "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,\
redact-thinking-2026-02-12,thinking-token-count-2026-05-13,context-management-2025-06-27,\
prompt-caching-scope-2026-01-05,mid-conversation-system-2026-04-07,advisor-tool-2026-03-01,\
advanced-tool-use-2025-11-20,effort-2025-11-24,extended-cache-ttl-2025-04-11,\
cache-diagnosis-2026-04-07";

#[derive(Serialize)]
struct SonnetRequest {
    model: String,
    max_tokens: u32,
    stream: bool,
    messages: Vec<serde_json::Value>,
    system: Vec<serde_json::Value>,
    tools: Vec<serde_json::Value>,
}

/// Build a full Anthropic tool schema from a drift Tool.
fn drift_tool_to_anthropic_schema(tool: &(dyn drift_tools::Tool + Send + Sync)) -> serde_json::Value {
    serde_json::json!({
        "name": tool.name(),
        "description": tool.description(),
        "input_schema": tool.parameters_schema(),
    })
}

fn build_drift_request(system_text: &str) -> SonnetRequest {
    // Build a real ToolRegistry with all built-in drift tools.
    let mut registry = drift_tools::ToolRegistry::new();
    registry.register("file_read", drift_tools::FileReadTool);
    registry.register("file_write", drift_tools::FileWriteTool);
    registry.register("file_edit", drift_tools::FileEditTool);
    registry.register("file_append", drift_tools::FileAppendTool);
    registry.register("file_copy", drift_tools::FileCopyTool);
    registry.register("file_move", drift_tools::FileMoveTool);
    registry.register("file_delete", drift_tools::FileDeleteTool);
    registry.register("file_exists", drift_tools::FileExistsTool);
    registry.register("file_info", drift_tools::FileInfoTool);
    registry.register("file_glob", drift_tools::FileGlobTool);
    registry.register("file_grep", drift_tools::FileGrepTool);
    registry.register("file_search", drift_tools::FileSearchTool);
    registry.register("directory_list", drift_tools::DirectoryListTool);
    registry.register("directory_create", drift_tools::DirectoryCreateTool);
    registry.register("shell_exec", drift_tools::ShellExecTool);
    registry.register("script_exec", drift_tools::ScriptExecTool);
    registry.register("web_fetch", drift_tools::WebFetchTool::default());
    registry.register("web_download", drift_tools::WebDownloadTool::default());

    let tools: Vec<_> = registry
        .list()
        .iter()
        .filter_map(|name| registry.get(name))
        .map(|tool| drift_tool_to_anthropic_schema(&*tool))
        .collect();

    let tool_count = tools.len();
    let tools_json = serde_json::to_string(&tools).unwrap();
    eprintln!(
        "Built {tool_count} drift tools, {:.0}KB tool schemas",
        tools_json.len() as f64 / 1024.0
    );

    SonnetRequest {
        model: "claude-sonnet-5".into(),
        max_tokens: 256,
        stream: false,
        messages: vec![serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "hi"}]
        })],
        system: vec![serde_json::json!({
            "type": "text",
            "text": system_text,
            "cache_control": {"type": "ephemeral"}
        })],
        tools,
    }
}

async fn test_sonnet(body: &SonnetRequest) -> Result<u16, String> {
    let token = env::var("ANTHROPIC_NATIVE_TEST_TOKEN")
        .map_err(|_| "ANTHROPIC_NATIVE_TEST_TOKEN not set".to_string())?;

    let client = reqwest::Client::new();
    let resp = client
        .post("https://api.anthropic.com/v1/messages?beta=true")
        .header("Authorization", format!("Bearer {token}"))
        .header("Anthropic-Beta", BETA)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .json(body)
        .send()
        .await
        .map_err(|e| format!("HTTP error: {e}"))?;

    let status = resp.status().as_u16();
    let body_text = resp.text().await.unwrap_or_default();

    if status == 200 {
        Ok(status)
    } else {
        let snippet: String = body_text.chars().take(200).collect();
        Err(format!("HTTP {status}: {snippet}"))
    }
}

/// Binary search to find the minimum system text that passes with drift tools.
/// Prints the threshold for use in drift's probe interval configuration.
#[tokio::test]
#[ignore = "requires ANTHROPIC_NATIVE_TEST_TOKEN env var"]
async fn detect_sonnet_gate_with_drift_tools() {
    let _ = env::var("ANTHROPIC_NATIVE_TEST_TOKEN")
        .expect("ANTHROPIC_NATIVE_TEST_TOKEN must be set");

    // Use a base system prompt similar to drift's coding agent
    let base_system = "You are drift, an interactive CLI agent that helps users \
        with software engineering tasks. You have access to file tools, shell \
        execution, and web fetching.";

    println!("=== Sonnet-5 Gate Detection (drift tools) ===");

    // Binary search for minimum system text
    let mut lo: usize = 0;
    let mut hi: usize = 100_000;
    let mut last_ok: Option<usize> = None;

    while lo < hi {
        let mid = (lo + hi) / 2;
        let padding = "x".repeat(mid.saturating_sub(base_system.len()));
        let sys = format!("{base_system}{padding}");
        let body = build_drift_request(&sys);
        let body_json = serde_json::to_string(&body).unwrap();
        let kb = body_json.len() / 1024;

        match test_sonnet(&body).await {
            Ok(code) if code == 200 => {
                println!("  ✅ 200 | {kb}KB | sys={mid} chars");
                last_ok = Some(mid);
                hi = mid;
            }
            Ok(code) => {
                println!("  ❌ {code} | {kb}KB | sys={mid} chars");
                lo = mid + 1;
            }
            Err(e) => {
                let tag = if e.contains("429") { "429" } else { "ERR" };
                println!("  ❌ {tag} | {kb}KB | sys={mid} chars");
                lo = mid + 1;
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }

    let threshold = last_ok.expect("Sonnet-5 gate could not be detected — all requests failed");

    // Verify: what does the minimum passing body look like?
    let min_body = build_drift_request(&"x".repeat(threshold));
    let min_kb = serde_json::to_string(&min_body).unwrap().len() / 1024;

    // What does drift's typical system prompt produce?
    let typical = build_drift_request(base_system);
    let typical_kb = serde_json::to_string(&typical).unwrap().len() / 1024;

    println!();
    println!("=== Results ===");
    println!("Gate threshold: {min_kb}KB body (system >= {threshold} chars)");
    let passes = if typical_kb >= min_kb { "✅ passes gate" } else { "❌ below gate" };
    println!(
        "Typical drift system ({base} chars) + {t} tools = {typical_kb}KB → {passes}",
        base = base_system.len(),
        t = 18,
    );

    // The probe interval should be set based on this threshold.
    // Drift's context_total() = input + cache_read + output.
    // The typical first-request input is dominated by the JSON body.
    // With cache_control, cached reads reduce subsequent input.
    println!(
        "Recommendation: set PROBE_INTERVAL based on ~{min_kb}KB minimum body size",
    );
}
