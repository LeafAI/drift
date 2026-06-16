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

use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;
use wiremock::matchers::{method, path};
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
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if let Some(found) = pred(&v, trimmed) {
                    return found;
                }
            }
        }
    };
    timeout(READ_TIMEOUT, fut).await.expect("timed out waiting for ACP message")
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
        init_result["protocolVersion"], json!(1),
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
