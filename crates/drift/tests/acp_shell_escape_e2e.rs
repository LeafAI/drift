//! Binary-level end-to-end tests for `!<command>` shell-escape support in
//! ACP mode (`crates/drift/src/shell_escape.rs`, wired into
//! `handle_prompt_request` in `acp_server.rs`).
//!
//! Mirrors `acp_e2e.rs`'s own harness pattern (spawn the real shipped
//! binary, speak newline-delimited JSON-RPC over its stdio) but never
//! actually calls the mock LLM: a `!<command>` prompt bypasses the
//! LLM/tool-calling loop entirely, exactly like a slash command does, so
//! these tests assert zero requests reach the mock server.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;
use wiremock::MockServer;

const READ_TIMEOUT: Duration = Duration::from_secs(20);

async fn send(stdin: &mut ChildStdin, id: i64, m: &str, params: Value) {
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": m, "params": params });
    let mut line = serde_json::to_string(&req).unwrap();
    line.push('\n');
    stdin.write_all(line.as_bytes()).await.expect("write request");
    stdin.flush().await.expect("flush request");
}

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
        \x20   base_url: {base_url}\n\
         permissions:\n\
        \x20 mode: enforce\n\
        \x20 deny: [\"shell:exec:*\"]\n"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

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

async fn initialize_and_new_session(
    stdin: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
    cwd: &str,
) -> String {
    send(stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} })).await;
    read_until(reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    send(stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    session_result["sessionId"].as_str().expect("sessionId").to_string()
}

/// Core happy-path test: `!echo <marker>` runs the command directly (no LLM
/// call at all -- deny-all `shell:exec:*` permission config proves this
/// bypasses the tool-calling/permission machinery entirely, since a real
/// `shell_exec` tool call would have been denied), streams the captured
/// stdout back, and reports success via a `ToolCall`/`ToolCallUpdate` pair.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_shell_escape_runs_command_and_streams_output() {
    let mock = MockServer::start().await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8");
    let session_id = initialize_and_new_session(&mut stdin, &mut reader, cwd).await;

    let marker = "SHELL_ESCAPE_E2E_MARKER_9c2f";
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": format!("!echo {marker}") }]
        }),
    )
    .await;

    let started: Value = read_until(&mut reader, |v, _| extract_tool_call(v, "tool_call")).await;
    assert_eq!(started["status"], "in_progress");

    let completed: Value =
        read_until(&mut reader, |v, _| extract_tool_call(v, "tool_call_update")).await;
    assert_eq!(completed["status"], "completed");
    let completed_text = completed.to_string();
    assert!(
        completed_text.contains(marker),
        "the tool_call_update must carry the captured command output: {completed_text}"
    );

    let stop_reason: String = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(3)))
            .then(|| v.get("result")?.get("stopReason")?.as_str())?
            .map(|s| s.to_string())
    })
    .await;
    assert_eq!(stop_reason, "end_turn");

    // Zero requests reached the mock LLM: the shell escape never entered the
    // tool-calling loop, so the deny-all shell:exec permission config was
    // never even consulted.
    let requests = mock.received_requests().await.unwrap();
    assert!(requests.is_empty(), "a `!<command>` escape must never call the LLM: {requests:?}");

    drop(stdin);
    let _ = child.kill().await;
}

/// A failing command must be reported as a failed `ToolCallUpdate`, and the
/// turn's own `PromptResponse` still ends normally (`end_turn`, not an
/// error) -- a shell command failing is not itself a protocol error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_shell_escape_reports_failure_status_for_a_nonzero_exit() {
    let mock = MockServer::start().await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8");
    let session_id = initialize_and_new_session(&mut stdin, &mut reader, cwd).await;

    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "!exit 7" }]
        }),
    )
    .await;

    let completed: Value =
        read_until(&mut reader, |v, _| extract_tool_call(v, "tool_call_update")).await;
    assert_eq!(completed["status"], "failed");

    let stop_reason: String = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(3)))
            .then(|| v.get("result")?.get("stopReason")?.as_str())?
            .map(|s| s.to_string())
    })
    .await;
    assert_eq!(stop_reason, "end_turn");

    drop(stdin);
    let _ = child.kill().await;
}

/// `!` with no trailing command must print a usage message and end the turn
/// immediately, without spawning anything or touching the LLM.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_shell_escape_with_no_command_shows_usage() {
    let mock = MockServer::start().await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8");
    let session_id = initialize_and_new_session(&mut stdin, &mut reader, cwd).await;

    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "!" }] }),
    )
    .await;

    let usage: String = read_until(&mut reader, |v, raw| {
        (v.get("method").and_then(|m| m.as_str()) == Some("session/update")
            && raw.contains("Usage: !<command>"))
        .then(|| raw.to_string())
    })
    .await;
    assert!(usage.contains("Usage: !<command>"));

    let requests = mock.received_requests().await.unwrap();
    assert!(requests.is_empty());

    drop(stdin);
    let _ = child.kill().await;
}

/// `session/cancel` sent mid-run must kill the still-running child and end
/// the turn with `stopReason: "cancelled"`, mirroring how a real LLM turn's
/// cancellation is reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_shell_escape_honors_session_cancel() {
    let mock = MockServer::start().await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8");
    let session_id = initialize_and_new_session(&mut stdin, &mut reader, cwd).await;

    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "!sleep 30" }] }),
    )
    .await;

    // Wait for the tool_call "in progress" announcement so the child is
    // definitely spawned and its cancel token is definitely registered
    // before racing a cancel against it.
    let _started: Value = read_until(&mut reader, |v, _| extract_tool_call(v, "tool_call")).await;

    let cancel = json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": session_id }
    });
    let mut line = serde_json::to_string(&cancel).unwrap();
    line.push('\n');
    stdin.write_all(line.as_bytes()).await.expect("write cancel");
    stdin.flush().await.expect("flush cancel");

    let stop_reason: String = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(3)) {
            return v.get("result")?.get("stopReason")?.as_str().map(|s| s.to_string());
        }
        None
    })
    .await;
    assert_eq!(
        stop_reason, "cancelled",
        "a session/cancel notification must abort a running !<command> with stopReason=cancelled"
    );

    drop(stdin);
    let _ = child.kill().await;
}
