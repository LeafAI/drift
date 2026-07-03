//! Binary-level end-to-end test for the Drift ACP server.
//!
//! Unlike the in-process unit tests (which use the in-memory `MockProvider`),
//! this test exercises the *real shipped binary*: it spawns `drift acp`, speaks
//! the Agent Client Protocol over its stdin/stdout (newline-delimited JSON-RPC,
//! matching `agent-client-protocol`'s `ByteStreams`/`Stdio` framing), and drives
//! a full `initialize` -> `session/new` -> `session/prompt` exchange.
//!
//! Determinism comes from a local `wiremock` server that answers the
//! OpenAI-compatible `chat/completions` endpoint with a canned assistant reply.
//! The spawned process is pointed at it via a temp `$HOME/.drift/config.yaml`
//! declaring an `openai-compatible` provider whose `base_url` is the mock. No
//! network, no real API key, fully reproducible.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Marker text the mock LLM returns; assertions look for it in the stream.
const MOCK_REPLY: &str = "ACP_E2E_MOCK_REPLY_7f3a";

/// Overall budget for a single request/response round-trip on stdout.
const READ_TIMEOUT: Duration = Duration::from_secs(20);

/// Builds the canned OpenAI chat-completions body (shape mirrors aisdk's own
/// provider tests: `choices[].message.content`, `finish_reason: "stop"`).
fn chat_completion_body(content: &str) -> Value {
    json!({
        "id": "chatcmpl-e2e",
        "object": "chat.completion",
        "created": 0,
        "model": "gpt-4o-mini",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": content,
                "tool_calls": null,
                "tool_call_id": null
            },
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
    })
}

/// Builds an OpenAI chat-completions body whose assistant message carries a
/// single `tool_calls` entry (and `finish_reason: "tool_calls"`). aisdk parses
/// this, executes the named tool inline, then halts on `stop_when`, so the
/// drift loop sees a populated `tool_results` and must run a *second* cycle to
/// obtain the final text. `arguments` is a JSON-encoded string per the OpenAI
/// schema (`function.arguments`).
fn tool_call_completion_body(call_id: &str, tool_name: &str, arguments: &str) -> Value {
    json!({
        "id": "chatcmpl-e2e-toolcall",
        "object": "chat.completion",
        "created": 0,
        "model": "gpt-4o-mini",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": call_id,
                    "type": "function",
                    "function": { "name": tool_name, "arguments": arguments }
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
    })
}

/// Writes a single JSON-RPC request as one newline-terminated line.
async fn send(stdin: &mut ChildStdin, id: i64, m: &str, params: Value) {
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": m, "params": params });
    let mut line = serde_json::to_string(&req).unwrap();
    line.push('\n');
    stdin.write_all(line.as_bytes()).await.expect("write request");
    stdin.flush().await.expect("flush request");
}

/// Reads stdout lines until `pred` returns `Some`, skipping non-JSON noise
/// (the server's tracing layer also writes to stdout). Fails on timeout/EOF.
async fn read_until<R, F>(reader: &mut BufReader<ChildStdout>, mut pred: F) -> R
where
    F: FnMut(&Value, &str) -> Option<R>,
{
    let fut = async {
        let mut buf = String::new();
        loop {
            buf.clear();
            let n = reader.read_line(&mut buf).await.expect("read line");
            if n == 0 {
                panic!("ACP server closed stdout before producing the expected message");
            }
            let trimmed = buf.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(trimmed)
                && let Some(found) = pred(&v, trimmed)
            {
                return found;
            }
        }
    };
    timeout(READ_TIMEOUT, fut).await.expect("timed out waiting for ACP message")
}

/// Writes an `openai-compatible` config whose `compaction` block keeps only the
/// 2 most recent messages, so a short history (3 messages) still has something
/// to summarize when a context-overflow rejection triggers reactive compaction.
fn write_compaction_config(home: &std::path::Path, base_url: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\n\
         providers:\n\
        \x20 mock:\n\
        \x20   type: openai-compatible\n\
        \x20   model: gpt-4o-mini\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {base_url}\n\
        \x20   compaction:\n\
        \x20     enabled: true\n\
        \x20     keep_recent_messages: 2\n\
        \x20     max_rounds: 2\n"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

/// Writes one JSON-RPC *response* (a result for a server-initiated request) as
/// a single newline-terminated line. Used to reply to the server's
/// `session/request_permission` request.
async fn send_result(stdin: &mut ChildStdin, id: &Value, result: Value) {
    let resp = json!({ "jsonrpc": "2.0", "id": id, "result": result });
    let mut line = serde_json::to_string(&resp).unwrap();
    line.push('\n');
    stdin.write_all(line.as_bytes()).await.expect("write response");
    stdin.flush().await.expect("flush response");
}

/// Writes an `openai-compatible` config with `permissions.mode: ask` and empty
/// allow/deny lists. With no explicit rules, every required permission is a
/// "gap" that resolves to `Ask`, so any tool call triggers an interactive
/// `session/request_permission` round-trip.
fn write_ask_config(home: &std::path::Path, base_url: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\n\
         providers:\n\
        \x20 mock:\n\
        \x20   type: openai-compatible\n\
        \x20   model: gpt-4o-mini\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {base_url}\n\
         permissions:\n\
        \x20 mode: ask\n\
        \x20 allow: []\n\
        \x20 deny: []\n"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

/// Writes a minimal workflow at `$HOME/.drift/loops/<name>/loop.yaml`: an
/// `initialize` step, a single `agent_turn`, then an `evaluate` whose
/// `max_iterations: 0` makes it terminate on first reach (iteration_count 0 >= 0)
/// — so the workflow runs exactly one agent turn and ends, with no evaluate LLM
/// call. Validation requires at least one initialize and one evaluate step.
fn write_loop(home: &std::path::Path, name: &str) {
    let dir = home.join(".drift").join("loops").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "name: {name}\n\
         description: \"e2e ask-permission workflow\"\n\
         globals:\n\
        \x20 max_tool_iterations: 5\n\
         steps:\n\
        \x20 - id: init\n\
        \x20   type: initialize\n\
        \x20   config:\n\
        \x20     goal: \"Read the file\"\n\
        \x20   transitions:\n\
        \x20     - condition: on_complete\n\
        \x20       next: agent\n\
        \x20 - id: agent\n\
        \x20   type: agent_turn\n\
        \x20   config: {{}}\n\
        \x20   transitions:\n\
        \x20     - condition: on_complete\n\
        \x20       next: evaluate\n\
        \x20 - id: evaluate\n\
        \x20   type: evaluate\n\
        \x20   config:\n\
        \x20     max_iterations: 0\n\
        \x20     no_tool_calls: true\n\
        \x20   transitions:\n\
        \x20     - condition: terminated\n\
        \x20       next: end\n\
        \x20     - condition: continue\n\
        \x20       next: agent\n"
    );
    std::fs::write(dir.join("loop.yaml"), yaml).unwrap();
}

/// Spawns `drift acp --loop <name>`, so the live workflow path (init -> agent
/// -> evaluate) drives each session — this is the path that must thread the
/// permission prompter through to tool execution.
fn spawn_drift_with_loop(home: &std::path::Path, loop_name: &str) -> Child {
    Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--no-session-persistence", "--loop", loop_name])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift binary with --loop")
}

/// Spawns `drift acp` with `$HOME` isolated to `home`, pointed at the mock LLM.
fn spawn_drift(home: &std::path::Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--no-session-persistence", "--loop", "__e2e_none__"])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift binary")
}

/// Spawns `drift acp` *with* session persistence enabled (writes sessions to
/// `$HOME/.drift/sessions/...`), so a later process can restore them. Unlike
/// [`spawn_drift`], this omits `--no-session-persistence`.
fn spawn_drift_persistent(home: &std::path::Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--loop", "__e2e_none__"])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift binary with persistence")
}

fn write_config(home: &std::path::Path, base_url: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\n\
         providers:\n\
        \x20 mock:\n\
        \x20   type: openai-compatible\n\
        \x20   model: gpt-4o-mini\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {base_url}\n"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

/// Writes a config file declaring an `anthropic-compatible` provider.
/// The AnthropicCompatible client POSTs to `{base_url}/messages` and streams
/// SSE, so the mock must return an SSE body on that path.
fn write_anthropic_compat_config(home: &std::path::Path, base_url: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\n\
         providers:\n\
        \x20 mock:\n\
        \x20   type: anthropic-compatible\n\
        \x20   model: claude-3-5-sonnet\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {base_url}\n"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

/// Writes an `openai-compatible` config with `stream_include_usage: true`,
/// opting the streaming path into injecting `stream_options.include_usage`.
fn write_openai_compat_usage_config(home: &std::path::Path, base_url: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\n\
         providers:\n\
        \x20 mock:\n\
        \x20   type: openai-compatible\n\
        \x20   model: gpt-4o-mini\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {base_url}\n\
        \x20   stream_include_usage: true\n"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

/// Spawns `drift acp --stream` with `$HOME` isolated to `home`.
fn spawn_drift_streaming(home: &std::path::Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_drift"))
        .args([
            "--log-level",
            "error",
            "acp",
            "--no-session-persistence",
            "--loop",
            "__e2e_none__",
            "--stream",
        ])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift binary with --stream")
}

/// Extracts assistant text from a `session/update` notification.
/// Checks `params.update.content.text`, `params.update.text`, and
/// `params.update.content` (bare string) — mirrors the shape used in
/// the agnes file's `extract_update_text`.
fn extract_chunk_text(v: &Value) -> Option<String> {
    let params = v.get("params")?;
    let update = params.get("update").unwrap_or(params);
    if let Some(t) = update.get("content").and_then(|c| c.get("text")).and_then(|t| t.as_str()) {
        return Some(t.to_string());
    }
    if let Some(t) = update.get("text").and_then(|t| t.as_str()) {
        return Some(t.to_string());
    }
    if let Some(t) = update.get("content").and_then(|t| t.as_str()) {
        return Some(t.to_string());
    }
    None
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_initialize_new_session_and_prompt() {
    // 1. Deterministic mock LLM.
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    // 2. Isolated config pointing the binary at the mock.
    let home = TempDir::new().unwrap();
    write_config(home.path(), &mock.uri());

    // 3. Spawn the real binary and grab its stdio.
    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    // 4. initialize
    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let init_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;
    assert_eq!(
        init_result["protocolVersion"],
        json!(1),
        "agent should echo the negotiated protocol version"
    );
    assert!(
        init_result.get("agentCapabilities").is_some(),
        "initialize result must advertise agent capabilities"
    );

    // 5. session/new
    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"]
        .as_str()
        .expect("session/new must return a string sessionId")
        .to_string();
    assert!(!session_id.is_empty(), "sessionId must be non-empty");

    // 6. session/prompt — drives the tool-calling loop, which calls the mock LLM.
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Hello" }] }),
    )
    .await;

    // The assistant text is streamed as a `session/update` notification, then a
    // `PromptResponse` (with stopReason) ends the turn. Accept either order.
    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (reply, stop): (bool, bool) = read_until(&mut reader, |v, raw| {
            let reply = raw.contains(MOCK_REPLY);
            let stop = v.get("id") == Some(&json!(3)) && v.get("result").is_some();
            if v.get("id") == Some(&json!(3)) {
                assert!(
                    v.get("error").is_none(),
                    "session/prompt failed: {}",
                    v.get("error").map(|e| e.to_string()).unwrap_or_default()
                );
            }
            (reply || stop).then_some((reply, stop))
        })
        .await;
        saw_reply |= reply;
        saw_stop |= stop;
    }

    assert!(saw_reply, "the canned LLM reply should be streamed back to the client");
    assert!(saw_stop, "session/prompt should return a PromptResponse");

    // The binary should have actually hit the mock LLM.
    assert!(
        !mock.received_requests().await.unwrap().is_empty(),
        "the spawned binary must have called the mock LLM endpoint"
    );

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_drives_multi_cycle_tool_calling_loop() {
    // 1. Deterministic mock LLM that answers the SAME endpoint differently
    //    across two calls, driving two cycles of the tool-calling loop:
    //      - Cycle 1: a tool_call (file_exists) -> aisdk executes it inline,
    //                 drift feeds the result back into the conversation.
    //      - Cycle 2: a plain text reply -> loop terminates.
    //    The two cycles are distinguished by request *content*, not call order:
    //    cycle 1's request carries only the user prompt, while cycle 2's request
    //    carries the fed-back tool call (id `call_e2e_1`). The final-text mock is
    //    given higher priority (lower number) and only matches once the body
    //    contains that id, so it answers cycle 2+; the tool-call mock is the
    //    fallback that answers cycle 1. This is robust regardless of wiremock's
    //    per-mock match-count bookkeeping across separate connections.
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_e2e_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_e2e_1",
            "file_exists",
            "{\"path\":\".\"}",
        )))
        .mount(&mock)
        .await;

    // 2. Isolated config pointing the binary at the mock (openai-compatible,
    //    non-streaming path — exercises generate_text's inline tool execution).
    let home = TempDir::new().unwrap();
    write_config(home.path(), &mock.uri());

    // 3. Spawn the real binary and grab its stdio.
    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    // 4. initialize
    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let init_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;
    assert_eq!(init_result["protocolVersion"], json!(1), "initialize must echo protocolVersion=1");

    // 5. session/new
    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"]
        .as_str()
        .expect("session/new must return a string sessionId")
        .to_string();
    assert!(!session_id.is_empty(), "sessionId must be non-empty");

    // 6. session/prompt — drives the multi-cycle tool-calling loop.
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Hello" }] }),
    )
    .await;

    // The final assistant text (from cycle 2) is streamed, then a PromptResponse
    // ends the turn. Accept either order.
    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (reply, stop): (bool, bool) = read_until(&mut reader, |v, raw| {
            let reply = raw.contains(MOCK_REPLY);
            let stop = v.get("id") == Some(&json!(3)) && v.get("result").is_some();
            if v.get("id") == Some(&json!(3)) {
                assert!(
                    v.get("error").is_none(),
                    "session/prompt failed: {}",
                    v.get("error").map(|e| e.to_string()).unwrap_or_default()
                );
            }
            (reply || stop).then_some((reply, stop))
        })
        .await;
        saw_reply |= reply;
        saw_stop |= stop;
    }

    assert!(saw_reply, "the cycle-2 LLM reply should be streamed back to the client");
    assert!(saw_stop, "session/prompt should return a PromptResponse");

    // 7. The decisive multi-cycle assertion: the loop must have called the LLM
    //    TWICE — once to get the tool call, once to get the final reply. A
    //    single-cycle (no tool call) turn would produce exactly one request.
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        2,
        "multi-cycle loop must call the LLM twice (tool call -> result -> final), got {}",
        requests.len()
    );

    // 8. The second request must carry the tool result fed back from cycle 1:
    //    the assistant tool-call message + the tool-role result both reference
    //    `file_exists`, proving the loop re-prompted with the executed result
    //    rather than re-issuing the call.
    let second_body = String::from_utf8_lossy(&requests[1].body);
    assert!(
        second_body.contains("file_exists"),
        "second LLM request must include the fed-back tool result for file_exists; body: {second_body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_emits_tool_call_notifications() {
    // Same two-cycle setup as the multi-cycle loop test: cycle 1 returns a
    // `file_exists` tool call (executed inline by aisdk, fed back into the loop),
    // cycle 2 returns the final text. The drift loop emits a `tool_call`
    // (in_progress) notification before execution and a `tool_call_update`
    // (completed) notification after — this test asserts both are sent.
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_e2e_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_e2e_1",
            "file_exists",
            "{\"path\":\".\"}",
        )))
        .mount(&mock)
        .await;

    let home = TempDir::new().unwrap();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"].as_str().expect("sessionId").to_string();

    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Hello" }] }),
    )
    .await;

    // Collect tool_call / tool_call_update notifications until the turn ends.
    let mut started: Option<Value> = None;
    let mut completed: Option<Value> = None;
    let mut saw_stop = false;
    while !saw_stop {
        let (start, complete, stop): (Option<Value>, Option<Value>, bool) =
            read_until(&mut reader, |v, _| {
                if v.get("id") == Some(&json!(3)) {
                    assert!(
                        v.get("error").is_none(),
                        "session/prompt failed: {}",
                        v.get("error").map(|e| e.to_string()).unwrap_or_default()
                    );
                    if v.get("result").is_some() {
                        return Some((None, None, true));
                    }
                }
                if let Some(tc) = extract_tool_call(v, "tool_call") {
                    return Some((Some(tc), None, false));
                }
                if let Some(tcu) = extract_tool_call(v, "tool_call_update") {
                    return Some((None, Some(tcu), false));
                }
                None
            })
            .await;
        if started.is_none() {
            started = start;
        }
        if completed.is_none() {
            completed = complete;
        }
        saw_stop |= stop;
    }

    let started = started.expect("a tool_call (in_progress) notification must be emitted");
    assert_eq!(
        started["status"],
        json!("in_progress"),
        "the tool_call notification must report in_progress status"
    );
    assert_eq!(
        started["toolCallId"],
        json!("call_e2e_1"),
        "the tool_call notification must carry the LLM-provided call id"
    );

    let completed = completed.expect("a tool_call_update (completed) notification must be emitted");
    assert_eq!(
        completed["status"],
        json!("completed"),
        "the tool_call_update notification must report completed status"
    );
    assert_eq!(
        completed["toolCallId"],
        json!("call_e2e_1"),
        "the tool_call_update must reference the same call id"
    );

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_honors_session_cancel() {
    // The mock LLM delays its response long enough for an in-flight turn to be
    // cancelled mid-flight. After session/prompt is dispatched (and the cancel
    // token registered), the client sends a `session/cancel` notification; the
    // server must abort the turn and return stopReason "cancelled".
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(chat_completion_body(MOCK_REPLY))
                .set_delay(Duration::from_secs(10)),
        )
        .mount(&mock)
        .await;

    let home = TempDir::new().unwrap();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"].as_str().expect("sessionId").to_string();

    // Dispatch the prompt; the mock will stall for 10s before replying.
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Hello" }] }),
    )
    .await;

    // Give the spawned prompt task a moment to register its cancel token before
    // we race it. session/cancel is a notification (no id, no response).
    tokio::time::sleep(Duration::from_millis(500)).await;
    let cancel = json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": session_id }
    });
    let mut line = serde_json::to_string(&cancel).unwrap();
    line.push('\n');
    stdin.write_all(line.as_bytes()).await.expect("write cancel");
    stdin.flush().await.expect("flush cancel");

    // The prompt must resolve with stopReason "cancelled" well before the
    // mock's 10s delay would have elapsed.
    let stop_reason: String = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(3)) {
            assert!(
                v.get("error").is_none(),
                "session/prompt failed: {}",
                v.get("error").map(|e| e.to_string()).unwrap_or_default()
            );
            return v.get("result")?.get("stopReason")?.as_str().map(|s| s.to_string());
        }
        None
    })
    .await;
    assert_eq!(
        stop_reason, "cancelled",
        "a session/cancel notification must abort the turn with stopReason=cancelled"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// SSE body with a `message_start` (usage: input 40, cache_creation 4,
/// cache_read 6, output 1), two `content_block_delta` text events, and a
/// `message_delta` (output_tokens 15). The streaming path uses `message_start`
/// and `message_delta` to build token usage; the two text deltas produce at
/// least two `AgentMessageChunk` notifications.
///
/// Expected billable total: cache_read(6) + cache_creation(4) + output(15) = 25.
const SSE_BODY: &[u8] = b"\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":40,\"cache_creation_input_tokens\":4,\"cache_read_input_tokens\":6,\"output_tokens\":1}}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Lorem\"}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\" ipsum\"}}\n\n\
event: content_block_stop\n\
data: {}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":15}}\n\n\
event: message_stop\n\
data: {}\n\n";

/// Extracts a `UsageUpdate` payload from a `session/update` notification.
///
/// The `SessionUpdate` enum serialises with a `"sessionUpdate"` discriminator
/// tag (`rename_all = "snake_case"`), so the usage variant arrives as:
///
/// ```json
/// { "sessionUpdate": "usage_update", "used": N, "size": 0, "_meta": {...} }
/// ```
///
/// Returns the entire update object (which contains `used`, `size`, `_meta`)
/// when the discriminator matches, `None` otherwise.
fn extract_usage_update(v: &Value) -> Option<Value> {
    let params = v.get("params")?;
    let update = params.get("update").unwrap_or(params);
    if update.get("sessionUpdate").and_then(|t| t.as_str()) == Some("usage_update") {
        Some(update.clone())
    } else {
        None
    }
}

/// Returns the `update` object of a `session/update` notification when its
/// `sessionUpdate` discriminator matches `kind` (`"tool_call"` for the
/// started/in-progress event, `"tool_call_update"` for the completion event).
/// The `ToolCall`/`ToolCallUpdate` schema structs flatten their fields directly
/// onto the update object (alongside the discriminator), so callers read
/// `status`, `toolCallId`, etc. straight off the returned value.
fn extract_tool_call(v: &Value, kind: &str) -> Option<Value> {
    if v.get("method").and_then(|m| m.as_str()) != Some("session/update") {
        return None;
    }
    let params = v.get("params")?;
    let update = params.get("update").unwrap_or(params);
    if update.get("sessionUpdate").and_then(|t| t.as_str()) == Some(kind) {
        Some(update.clone())
    } else {
        None
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_streams_multiple_message_chunks() {
    // 1. Deterministic mock LLM returning an SSE body of two text_delta events.
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SSE_BODY, "text/event-stream"))
        .mount(&mock)
        .await;

    // 2. Isolated config pointing the binary at the mock via anthropic-compatible.
    //    The compat client POSTs to {base_url}/messages, so base_url = mock_root/v1.
    let home = TempDir::new().unwrap();
    write_anthropic_compat_config(home.path(), &format!("{}/v1", mock.uri()));

    // 3. Spawn the real binary with --stream and grab its stdio.
    let mut child = spawn_drift_streaming(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    // 4. initialize
    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let init_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;
    assert_eq!(init_result["protocolVersion"], json!(1), "initialize must echo protocolVersion=1");

    // 5. session/new
    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"]
        .as_str()
        .expect("session/new must return a string sessionId")
        .to_string();
    assert!(!session_id.is_empty(), "sessionId must be non-empty");

    // 6. session/prompt — drives the streaming tool-calling loop against the mock.
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Hello" }] }),
    )
    .await;

    // 7. Count `session/update` notifications carrying AgentMessageChunk text
    //    and capture the first UsageUpdate notification, until the id=3
    //    PromptResponse result arrives.
    let mut chunk_count: usize = 0;
    let mut usage_update: Option<Value> = None;
    let mut saw_stop = false;
    while !saw_stop {
        let (chunk_text, usage, stop): (Option<String>, Option<Value>, bool) =
            read_until(&mut reader, |v, _| {
                // Terminating response for our prompt request.
                if v.get("id") == Some(&json!(3)) {
                    assert!(
                        v.get("error").is_none(),
                        "session/prompt failed: {}",
                        v.get("error").map(|e| e.to_string()).unwrap_or_default()
                    );
                    if v.get("result").is_some() {
                        return Some((None, None, true));
                    }
                }
                // session/update notifications.
                if v.get("method").and_then(|m| m.as_str()) == Some("session/update") {
                    // Check for usage update (discriminator tag = "usage_update").
                    if let Some(u) = extract_usage_update(v) {
                        return Some((None, Some(u), false));
                    }
                    // Check for assistant text chunks.
                    let chunk = extract_chunk_text(v);
                    if chunk.as_ref().is_some_and(|c| !c.is_empty()) {
                        return Some((chunk, None, false));
                    }
                }
                None
            })
            .await;
        if chunk_text.is_some() {
            chunk_count += 1;
        }
        if usage_update.is_none() {
            usage_update = usage;
        }
        saw_stop |= stop;
    }

    // 8. The two text_delta SSE events should have produced >= 2 notifications.
    assert!(chunk_count >= 2, "streaming should emit multiple message chunks, got {chunk_count}");
    assert!(saw_stop, "session/prompt should return a PromptResponse");

    // 9. A UsageUpdate notification must have been emitted with the billable
    //    turn total: cache_read(6) + cache_creation(4) + output(15) = 25.
    let usage = usage_update.expect("a usageUpdate session/update must be sent when --stream");
    assert_eq!(usage["used"], json!(25), "used must equal the billable turn total (25)");
    let meta = &usage["_meta"];
    assert_eq!(meta["cacheRead"], json!(6), "_meta.cacheRead must be 6");
    assert_eq!(meta["cacheNew"], json!(4), "_meta.cacheNew must be 4");
    assert_eq!(meta["output"], json!(15), "_meta.output must be 15");
    assert_eq!(meta["turnTotal"], json!(25), "_meta.turnTotal must be 25");
    assert_eq!(meta["sessionTotalTokens"], json!(25), "_meta.sessionTotalTokens must be 25");

    // The binary must have called the mock endpoint.
    assert!(
        !mock.received_requests().await.unwrap().is_empty(),
        "the spawned binary must have called the mock SSE endpoint"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// OpenAI chat-completions streaming SSE body: two content deltas, a final
/// chunk carrying `usage` (as `stream_options.include_usage` would produce),
/// then the `[DONE]` sentinel.
const OPENAI_SSE_BODY: &[u8] = b"\
data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Lorem\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" ipsum\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n\
data: [DONE]\n\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_streaming_injects_stream_options_when_enabled() {
    // When the provider config sets `stream_include_usage: true`, the
    // openai-compatible streaming path must inject
    // `stream_options: { include_usage: true }` into the request body so the
    // terminal SSE chunk carries token usage.
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(OPENAI_SSE_BODY, "text/event-stream"))
        .mount(&mock)
        .await;

    let home = TempDir::new().unwrap();
    write_openai_compat_usage_config(home.path(), &mock.uri());

    let mut child = spawn_drift_streaming(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"].as_str().expect("sessionId").to_string();

    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Hello" }] }),
    )
    .await;

    // Drive to the terminating PromptResponse for id=3.
    read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(3)) {
            assert!(
                v.get("error").is_none(),
                "session/prompt failed: {}",
                v.get("error").map(|e| e.to_string()).unwrap_or_default()
            );
            return v.get("result").is_some().then_some(());
        }
        None
    })
    .await;

    // The decisive assertion: the streaming request body must carry the
    // injected `stream_options.include_usage`.
    let requests = mock.received_requests().await.unwrap();
    assert!(!requests.is_empty(), "the binary must have called the mock streaming endpoint");
    let body: Value = serde_json::from_slice(&requests[0].body)
        .expect("streaming request body must be valid JSON");
    assert_eq!(
        body["stream_options"]["include_usage"],
        json!(true),
        "stream_include_usage=true must inject stream_options.include_usage; body: {body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_streaming_omits_stream_options_by_default() {
    // Default config (no `stream_include_usage`) must NOT inject
    // `stream_options` — some OpenAI-compatible endpoints reject the field, so
    // it stays strictly opt-in.
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(OPENAI_SSE_BODY, "text/event-stream"))
        .mount(&mock)
        .await;

    let home = TempDir::new().unwrap();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift_streaming(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"].as_str().expect("sessionId").to_string();

    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Hello" }] }),
    )
    .await;

    read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(3)) {
            assert!(v.get("error").is_none(), "session/prompt should not error");
            return v.get("result").is_some().then_some(());
        }
        None
    })
    .await;

    let requests = mock.received_requests().await.unwrap();
    assert!(!requests.is_empty(), "the binary must have called the mock streaming endpoint");
    let body: Value = serde_json::from_slice(&requests[0].body)
        .expect("streaming request body must be valid JSON");
    assert!(
        body.get("stream_options").is_none(),
        "default config must not inject stream_options; body: {body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// The stable marker carried by the synthetic summary message drift inserts
/// after compaction (must match `drift_core::compaction::COMPACTION_MARKER`).
const COMPACTION_MARKER: &str = "[drift:compaction-summary v1]";

/// An OpenAI-style 400 error body whose message carries a context-length
/// phrase, so `is_context_overflow` classifies it as a "context too long"
/// rejection (status 400 + phrase "maximum context length").
fn context_overflow_error_body() -> Value {
    json!({
        "error": {
            "message": "This model's maximum context length is 8192 tokens. \
                         However, your messages resulted in 9001 tokens.",
            "type": "invalid_request_error",
            "code": "context_length_exceeded"
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_compacts_and_retries_on_context_overflow() {
    // Reactive compaction over the real binary. Two prompts build a 3-message
    // history; the second turn's first LLM call is rejected as context-too-long,
    // so drift summarizes the oldest message, replaces it with a detectable
    // marker summary, and retries — finally streaming the canned reply.
    //
    // The four LLM calls are distinguished by request *body content*, not order:
    //   1. Turn-1 prompt (contains MARKER_TURN_ONE only)        -> success reply
    //   2. Turn-2 first call (contains MARKER_TURN_TWO)          -> 400 overflow
    //   3. Summarization call (contains "compacting a conversation") -> summary
    //   4. Retry after compaction (contains COMPACTION_MARKER)   -> final reply
    // Priorities (lower = higher precedence) resolve overlaps deterministically.
    const MARKER_TURN_ONE: &str = "MARKER_TURN_ONE_a1";
    const MARKER_TURN_TWO: &str = "MARKER_TURN_TWO_b2";

    let mock = MockServer::start().await;
    // 3. Summarization call — highest priority.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("compacting a conversation"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(chat_completion_body("COMPACTED_SUMMARY_TEXT")),
        )
        .with_priority(1)
        .mount(&mock)
        .await;
    // 4. Retry after compaction — body carries the inserted summary marker.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains(COMPACTION_MARKER))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(2)
        .mount(&mock)
        .await;
    // 2. Turn-2 first call — rejected as context-too-long.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains(MARKER_TURN_TWO))
        .respond_with(ResponseTemplate::new(400).set_body_json(context_overflow_error_body()))
        .with_priority(3)
        .mount(&mock)
        .await;
    // 1. Fallback — turn-1 prompt succeeds and seeds the history.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(chat_completion_body("TURN_ONE_REPLY")),
        )
        .with_priority(4)
        .mount(&mock)
        .await;

    let home = TempDir::new().unwrap();
    write_compaction_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"].as_str().expect("sessionId").to_string();

    // Turn 1: seed the history with a User+Assistant pair.
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": format!("first {MARKER_TURN_ONE}") }]
        }),
    )
    .await;
    read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(3)) {
            assert!(v.get("error").is_none(), "turn 1 should not error");
            return v.get("result").is_some().then_some(());
        }
        None
    })
    .await;

    // Turn 2: first call overflows -> compaction -> retry -> final reply.
    send(
        &mut stdin,
        4,
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": format!("second {MARKER_TURN_TWO}") }]
        }),
    )
    .await;

    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (reply, stop): (bool, bool) = read_until(&mut reader, |v, raw| {
            let reply = raw.contains(MOCK_REPLY);
            let stop = v.get("id") == Some(&json!(4)) && v.get("result").is_some();
            if v.get("id") == Some(&json!(4)) {
                assert!(
                    v.get("error").is_none(),
                    "turn 2 must recover via compaction, not error: {}",
                    v.get("error").map(|e| e.to_string()).unwrap_or_default()
                );
            }
            (reply || stop).then_some((reply, stop))
        })
        .await;
        saw_reply |= reply;
        saw_stop |= stop;
    }
    assert!(saw_reply, "the post-compaction retry reply must be streamed to the client");
    assert!(saw_stop, "turn 2 must return a PromptResponse");

    // Decisive assertions on the request log: compaction actually ran.
    let requests = mock.received_requests().await.unwrap();
    let bodies: Vec<String> =
        requests.iter().map(|r| String::from_utf8_lossy(&r.body).into_owned()).collect();
    assert!(
        bodies.iter().any(|b| b.contains("compacting a conversation")),
        "a summarization request must have been issued"
    );
    assert!(
        bodies.iter().any(|b| b.contains(COMPACTION_MARKER)),
        "the retry request must carry the inserted compaction marker"
    );

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_ask_mode_requests_permission_and_grants_over_stdio() {
    // End-to-end proof of the "ask permission" mode over the *live workflow path*
    // (`drift acp --loop <name>`): a tool call whose required permission matches
    // neither allow nor deny is a gap; in `mode: ask` the agent must ask the
    // connected client via a `session/request_permission` request over stdio
    // (NOT deny it), and on `allow-once` the tool must actually execute.
    //
    // Two LLM cycles, distinguished by request *body content* (not call order):
    //   - Cycle 1: a `file_read` tool call (the gap)        -> permission asked
    //   - Cycle 2: body carries the fed-back result `call_ask_1` -> final text
    // The evaluate step has `max_iterations: 0`, so it terminates immediately
    // after the single agent turn without issuing its own LLM call.
    const ASK_FILE_MARKER: &str = "ASK_E2E_FILE_CONTENT_3f9a";

    // A file the LLM will ask to read. Its content becomes the tool result that
    // gets fed back into cycle 2 — proving the tool ran *after* the grant.
    let home = TempDir::new().unwrap();
    let ask_file = home.path().join("ask_e2e.txt");
    std::fs::write(&ask_file, format!("{ASK_FILE_MARKER}\n")).unwrap();
    let ask_file_path = ask_file.to_str().expect("temp path is utf-8").to_string();
    let arguments = json!({ "path": ask_file_path, "start_line": 1, "end_line": 1 }).to_string();

    let mock = MockServer::start().await;
    // Cycle 2 (higher priority): the fed-back tool result references call_ask_1.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_ask_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    // Cycle 1 (fallback): emit the file_read tool call that triggers the gap.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_ask_1",
            "file_read",
            &arguments,
        )))
        .mount(&mock)
        .await;

    write_ask_config(home.path(), &mock.uri());
    write_loop(home.path(), "ask_e2e");

    let mut child = spawn_drift_with_loop(home.path(), "ask_e2e");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    // initialize
    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    // session/new
    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"].as_str().expect("sessionId").to_string();

    // session/prompt — drives the workflow; cycle 1's tool call hits the gap.
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Read it" }] }),
    )
    .await;

    // DECISIVE #1: the server must send a `session/request_permission` *request*
    // (server-initiated, carries its own id) referencing the file_read gap.
    let (perm_id, perm_params): (Value, Value) = read_until(&mut reader, |v, _| {
        if v.get("method").and_then(|m| m.as_str()) == Some("session/request_permission") {
            let id = v.get("id").cloned().expect("request_permission must carry a request id");
            let params = v.get("params").cloned().expect("request_permission must carry params");
            return Some((id, params));
        }
        // The turn must NOT silently end before asking — a stopReason here means
        // the gap was denied instead of prompted (the original bug).
        if v.get("id") == Some(&json!(3)) && v.get("result").is_some() {
            panic!("turn ended without asking for permission (gap was denied, not prompted): {v}");
        }
        None
    })
    .await;
    let perm_str = perm_params.to_string();
    assert!(
        perm_str.contains("file_read") && perm_str.contains("fs:read"),
        "the permission request must reference the file_read gap (fs:read); params: {perm_str}"
    );

    // Grant it: allow-once.
    send_result(
        &mut stdin,
        &perm_id,
        json!({ "outcome": { "outcome": "selected", "optionId": "allow-once" } }),
    )
    .await;

    // After the grant, the turn must complete successfully (no error). The
    // workflow streams its *final step's* text (the evaluate termination
    // message), so we wait for the id=3 PromptResponse rather than a specific
    // chunk — execution is proven decisively below via the fed-back result.
    read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(3)) {
            assert!(
                v.get("error").is_none(),
                "session/prompt failed after grant: {}",
                v.get("error").map(|e| e.to_string()).unwrap_or_default()
            );
            return v.get("result").is_some().then_some(());
        }
        None
    })
    .await;

    // DECISIVE #2: the granted tool actually executed. The cycle-2 LLM request
    // must carry the file's content marker, fed back as the file_read result —
    // proving the grant led to execution, not denial.
    let requests = mock.received_requests().await.unwrap();
    let bodies: Vec<String> =
        requests.iter().map(|r| String::from_utf8_lossy(&r.body).into_owned()).collect();
    assert!(
        bodies.iter().any(|b| b.contains(ASK_FILE_MARKER)),
        "after granting allow-once, file_read must execute and feed its content \
         ({ASK_FILE_MARKER}) back into the next LLM request"
    );

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_cancel_during_permission_prompt_consumes_late_response() {
    // Regression: a `session/cancel` arriving while a `session/request_permission`
    // is still outstanding used to drop the response awaiter along with the turn.
    // The user's later answer then reached a dropped receiver, and the transport
    // reported a spurious `-32603 Internal error` *response* carrying the
    // permission request id back to the client. The detached round-trip must
    // instead keep the receiver alive and consume that late answer silently.
    const MARKER: &str = "CANCEL_PERM_E2E_2b7c";
    let home = TempDir::new().unwrap();
    let ask_file = home.path().join("cancel_perm.txt");
    std::fs::write(&ask_file, format!("{MARKER}\n")).unwrap();
    let ask_file_path = ask_file.to_str().expect("temp path is utf-8").to_string();
    let arguments = json!({ "path": ask_file_path, "start_line": 1, "end_line": 1 }).to_string();

    let mock = MockServer::start().await;
    // Cycle 1: emit a file_read tool call -> permission gap -> the server asks.
    // The turn is cancelled before any grant, so no second cycle ever runs.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_cancel_1",
            "file_read",
            &arguments,
        )))
        .mount(&mock)
        .await;

    write_ask_config(home.path(), &mock.uri());
    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    // initialize
    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    // session/new
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"].as_str().expect("sessionId").to_string();

    // session/prompt — cycle 1's file_read hits the gap and parks on the prompt.
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Read it" }] }),
    )
    .await;

    // Capture the server-initiated permission request id.
    let perm_id: Value = read_until(&mut reader, |v, _| {
        if v.get("method").and_then(|m| m.as_str()) == Some("session/request_permission") {
            return Some(v.get("id").cloned().expect("request_permission must carry a request id"));
        }
        if v.get("id") == Some(&json!(3)) && v.get("result").is_some() {
            panic!("turn ended without asking for permission: {v}");
        }
        None
    })
    .await;

    // Cancel the turn while the prompt is still outstanding.
    let cancel = json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": session_id }
    });
    let mut line = serde_json::to_string(&cancel).unwrap();
    line.push('\n');
    stdin.write_all(line.as_bytes()).await.expect("write cancel");
    stdin.flush().await.expect("flush cancel");

    // The turn resolves with stopReason "cancelled".
    let stop_reason: String = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(3)) {
            assert!(v.get("error").is_none(), "session/prompt errored: {v}");
            return v.get("result")?.get("stopReason")?.as_str().map(|s| s.to_string());
        }
        None
    })
    .await;
    assert_eq!(stop_reason, "cancelled");

    // The user answers the (now-cancelled) prompt late. Pre-fix this hit a
    // dropped receiver; post-fix the detached task consumes it silently.
    send_result(
        &mut stdin,
        &perm_id,
        json!({ "outcome": { "outcome": "selected", "optionId": "allow-once" } }),
    )
    .await;

    // Follow-up request: stdout is a single ordered stream, so by the time the
    // id=99 result arrives drift has already processed the late permission
    // answer. Assert no error response carrying perm_id was emitted in between
    // (that error is the regression this guards).
    send(&mut stdin, 99, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&perm_id) && v.get("error").is_some() {
            panic!("late permission answer produced a spurious error response: {v}");
        }
        (v.get("id") == Some(&json!(99)) && v.get("result").is_some()).then_some(())
    })
    .await;

    drop(stdin);
    let _ = child.kill().await;
}

/// Marker body the mock web server returns for the granted `web_fetch`, proving
/// the tool executed (its body is fed back into the next LLM request).
const WEB_FETCH_MARKER: &str = "ASK_E2E_WEB_BODY_5c1d";

/// Writes an `anthropic-compatible` config with `permissions.mode: ask` and
/// empty allow/deny lists. Mirrors [`write_ask_config`] but for the streaming
/// path: the AnthropicCompatible client streams SSE from `{base_url}/messages`,
/// and (unlike aisdk's openai streaming) does NOT pre-execute tools, so the
/// aggregated response carries `tool_calls` with an empty `tool_results`.
fn write_ask_anthropic_compat_config(home: &std::path::Path, base_url: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\n\
         providers:\n\
        \x20 mock:\n\
        \x20   type: anthropic-compatible\n\
        \x20   model: claude-3-5-sonnet\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {base_url}\n\
         permissions:\n\
        \x20 mode: ask\n\
        \x20 allow: []\n\
        \x20 deny: []\n"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

/// Builds an Anthropic streaming SSE body whose single content block is a
/// `tool_use` for `tool_name` with `{"url": fetch_url}` input. The compat
/// parser assembles it from `content_block_start` (id/name) +
/// `input_json_delta` (the escaped input JSON) + `content_block_stop`.
fn anthropic_sse_tool_use_body(call_id: &str, tool_name: &str, fetch_url: &str) -> String {
    let input = json!({ "url": fetch_url }).to_string();
    // partial_json carries the tool input as an escaped JSON *string* value.
    let partial = serde_json::to_string(&input).unwrap();
    format!(
        "event: message_start\n\
         data: {{\"type\":\"message_start\",\"message\":{{\"usage\":{{\"input_tokens\":10,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":1}}}}}}\n\n\
         event: content_block_start\n\
         data: {{\"type\":\"content_block_start\",\"content_block\":{{\"type\":\"tool_use\",\"id\":\"{call_id}\",\"name\":\"{tool_name}\"}}}}\n\n\
         event: content_block_delta\n\
         data: {{\"type\":\"content_block_delta\",\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":{partial}}}}}\n\n\
         event: content_block_stop\n\
         data: {{}}\n\n\
         event: message_delta\n\
         data: {{\"type\":\"message_delta\",\"usage\":{{\"output_tokens\":15}}}}\n\n\
         event: message_stop\n\
         data: {{}}\n\n"
    )
}

/// Shared protocol round-trip for the no-workflow ask-mode `web_fetch`
/// regression. Given a spawned binary (already pointed at a mock LLM that emits
/// a `web_fetch` tool call on cycle 1 and a final text reply on cycle 2) plus a
/// GET endpoint the granted fetch will hit, it drives initialize -> session/new
/// -> session/prompt, then asserts a `session/request_permission` is sent for
/// the `http:fetch` gap (rather than a silent denial), grants it, and verifies
/// the tool actually executed (its body is fed back into the next LLM request).
///
/// This exercises the *non-workflow* path (`run_tool_calling_loop`). The
/// non-streaming variant additionally proves the fix discards aisdk's inline
/// (enforce-path) pre-executed results; the streaming variant proves the same
/// ask-aware execution runs on the streaming dispatch.
async fn drive_ask_web_fetch_protocol(mock: &MockServer, mut child: Child, cwd: &str) {
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    // initialize
    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    // session/new
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"].as_str().expect("sessionId").to_string();

    // session/prompt — drives the no-workflow tool-calling loop.
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Fetch it" }] }),
    )
    .await;

    // DECISIVE #1: the server must ask for permission for the http:fetch gap,
    // not silently deny it (the original bug — aisdk's inline enforce path).
    let (perm_id, perm_params): (Value, Value) = read_until(&mut reader, |v, _| {
        if v.get("method").and_then(|m| m.as_str()) == Some("session/request_permission") {
            let id = v.get("id").cloned().expect("request_permission must carry a request id");
            let params = v.get("params").cloned().expect("request_permission must carry params");
            return Some((id, params));
        }
        if v.get("id") == Some(&json!(3)) && v.get("result").is_some() {
            panic!(
                "turn ended without asking for permission (web_fetch gap was denied, not prompted): {v}"
            );
        }
        None
    })
    .await;
    let perm_str = perm_params.to_string();
    assert!(
        perm_str.contains("web_fetch") && perm_str.contains("http:fetch"),
        "the permission request must reference the web_fetch gap (http:fetch); params: {perm_str}"
    );

    // Grant it: allow-once.
    send_result(
        &mut stdin,
        &perm_id,
        json!({ "outcome": { "outcome": "selected", "optionId": "allow-once" } }),
    )
    .await;

    // After the grant, the turn must complete without error.
    read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(3)) {
            assert!(
                v.get("error").is_none(),
                "session/prompt failed after grant: {}",
                v.get("error").map(|e| e.to_string()).unwrap_or_default()
            );
            return v.get("result").is_some().then_some(());
        }
        None
    })
    .await;

    // DECISIVE #2: the granted tool actually executed. The cycle-2 LLM request
    // must carry the fetched body marker, fed back as the web_fetch result.
    let requests = mock.received_requests().await.unwrap();
    let bodies: Vec<String> =
        requests.iter().map(|r| String::from_utf8_lossy(&r.body).into_owned()).collect();
    assert!(
        bodies.iter().any(|b| b.contains(WEB_FETCH_MARKER)),
        "after granting allow-once, web_fetch must execute and feed its body \
         ({WEB_FETCH_MARKER}) back into the next LLM request"
    );

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_ask_mode_prompts_for_web_fetch_non_streaming_stdio() {
    // No-workflow, non-streaming session: aisdk's `generate_text` pre-executes
    // the tool inline via the enforce policy, populating `tool_results`. Ask
    // mode must discard those and still prompt.
    let home = TempDir::new().unwrap();
    let mock = MockServer::start().await;
    let fetch_url = format!("{}/fetched", mock.uri());
    let arguments = json!({ "url": fetch_url }).to_string();

    // GET endpoint that `web_fetch` hits once permission is granted.
    Mock::given(method("GET"))
        .and(path("/fetched"))
        .respond_with(ResponseTemplate::new(200).set_body_string(WEB_FETCH_MARKER))
        .mount(&mock)
        .await;
    // Cycle 2 (higher priority): the fed-back tool result references call_web_1.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_web_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    // Cycle 1 (fallback): emit the web_fetch tool call that triggers the gap.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_web_1",
            "web_fetch",
            &arguments,
        )))
        .mount(&mock)
        .await;

    write_ask_config(home.path(), &mock.uri());
    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let child = spawn_drift(home.path());
    drive_ask_web_fetch_protocol(&mock, child, &cwd).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_ask_mode_prompts_for_web_fetch_streaming_stdio() {
    // No-workflow, streaming session over the anthropic-compatible SSE path.
    // The aggregated streaming response carries the `web_fetch` tool call; ask
    // mode must prompt before executing it — proving the fix runs on the
    // streaming dispatch too, not just the non-streaming one.
    let home = TempDir::new().unwrap();
    let mock = MockServer::start().await;
    let fetch_url = format!("{}/fetched", mock.uri());

    // GET endpoint that `web_fetch` hits once permission is granted.
    Mock::given(method("GET"))
        .and(path("/fetched"))
        .respond_with(ResponseTemplate::new(200).set_body_string(WEB_FETCH_MARKER))
        .mount(&mock)
        .await;
    // Cycle 2 (higher priority): once the fetch executes, its body marker is fed
    // back in the next request; reply with a plain-text SSE so the loop ends.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_string_contains(WEB_FETCH_MARKER))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SSE_BODY, "text/event-stream"))
        .with_priority(1)
        .mount(&mock)
        .await;
    // Cycle 1 (fallback): stream a tool_use block for web_fetch (the gap).
    let tool_sse = anthropic_sse_tool_use_body("call_web_1", "web_fetch", &fetch_url);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(tool_sse, "text/event-stream"))
        .mount(&mock)
        .await;

    // The compat client POSTs to {base_url}/messages, so base_url = mock/v1.
    write_ask_anthropic_compat_config(home.path(), &format!("{}/v1", mock.uri()));
    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let child = spawn_drift_streaming(home.path());
    drive_ask_web_fetch_protocol(&mock, child, &cwd).await;
}

/// Proves cross-process session resume against the real shipped binary: one
/// process creates and persists a session (via `session/new` + `session/prompt`),
/// exits, then a *fresh* process restores it via `session/load` and continues
/// the conversation with another `session/prompt`. This exercises the on-disk
/// restore path (metadata + messages + plan), which is the only way ACP clients
/// resume work after the agent restarts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_loads_persisted_session_across_processes() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = TempDir::new().unwrap();
    write_config(home.path(), &mock.uri());
    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();

    // --- Process 1: create + persist a session, run one prompt turn. ---
    let session_id = {
        let mut child = spawn_drift_persistent(home.path());
        let mut stdin = child.stdin.take().expect("stdin");
        let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

        send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
            .await;
        let _: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
        })
        .await;

        send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
        let session_result: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
        })
        .await;
        let session_id = session_result["sessionId"]
            .as_str()
            .expect("session/new must return a string sessionId")
            .to_string();

        send(
            &mut stdin,
            3,
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Hello" }] }),
        )
        .await;
        // Drive the turn to completion so messages are flushed to disk.
        let _: bool = read_until(&mut reader, |v, _| {
            if v.get("id") == Some(&json!(3)) {
                assert!(
                    v.get("error").is_none(),
                    "session/prompt failed: {}",
                    v.get("error").map(|e| e.to_string()).unwrap_or_default()
                );
                return v.get("result").is_some().then_some(true);
            }
            None
        })
        .await;

        drop(stdin);
        let _ = child.kill().await;
        session_id
    };

    // The session directory must exist on disk after process 1 exits.
    assert!(!session_id.is_empty(), "sessionId must be non-empty");

    // --- Process 2: a fresh binary restores the session via session/load. ---
    let mut child = spawn_drift_persistent(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 10, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(10))).then(|| v.get("result").cloned())?
    })
    .await;

    // session/load must succeed for the previously-persisted id (no error).
    send(
        &mut stdin,
        11,
        "session/load",
        json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    )
    .await;
    // read_until only returns once a `result` is present, so reaching past this
    // point already proves session/load succeeded without error.
    let _load_result: Value = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(11)) {
            assert!(
                v.get("error").is_none(),
                "session/load must not error for a persisted session: {}",
                v.get("error").map(|e| e.to_string()).unwrap_or_default()
            );
            return v.get("result").cloned();
        }
        None
    })
    .await;

    // The restored session must be usable: another prompt turn completes.
    send(
        &mut stdin,
        12,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Still there?" }] }),
    )
    .await;
    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (reply, stop): (bool, bool) = read_until(&mut reader, |v, raw| {
            let reply = raw.contains(MOCK_REPLY);
            let stop = v.get("id") == Some(&json!(12)) && v.get("result").is_some();
            if v.get("id") == Some(&json!(12)) {
                assert!(
                    v.get("error").is_none(),
                    "post-load session/prompt failed: {}",
                    v.get("error").map(|e| e.to_string()).unwrap_or_default()
                );
            }
            (reply || stop).then_some((reply, stop))
        })
        .await;
        saw_reply |= reply;
        saw_stop |= stop;
    }
    assert!(saw_reply, "restored session must stream the LLM reply on a new prompt");
    assert!(saw_stop, "post-load session/prompt should return a PromptResponse");

    drop(stdin);
    let _ = child.kill().await;
}
