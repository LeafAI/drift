//! Binary-level end-to-end test against a **real** OpenAI-compatible provider.
//!
//! Unlike `acp_e2e.rs` (which pins a deterministic `wiremock` LLM), this test
//! spawns the real `drift acp` binary and drives a full
//! `initialize -> session/new -> session/prompt` exchange against the live
//! `agnes` provider the operator has configured in `~/.drift/config.yaml`.
//! It proves the shipped binary's ACP surface works against a genuine
//! OpenAI-compatible endpoint, not just a canned mock.
//!
//! Because it requires real credentials and network access, it is marked
//! `#[ignore]` — the default `cargo test` run skips it. Run it explicitly:
//!
//! ```bash
//! cargo test -p drift --test acp_e2e_agnes -- --ignored --nocapture
//! ```
//!
//! Prerequisite: `~/.drift/config.yaml` must declare an `agnes` provider, e.g.
//!
//! ```yaml
//! providers:
//!   agnes:
//!     type: openai-compatible
//!     model: <model-name>
//!     api_key: <key>          # or via the provider's env var
//!     base_url: https://<agnes-endpoint>/v1
//! ```
//!
//! If `agnes` is absent the test panics with setup instructions (running an
//! `--ignored` test is an explicit opt-in, so a missing provider is a hard
//! error rather than a silent skip).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use serde_yaml::Value as Yaml;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

/// A real network round-trip is far slower than the mock; give it room.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Writes a single JSON-RPC request as one newline-terminated line.
async fn send(stdin: &mut ChildStdin, id: i64, m: &str, params: Value) {
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": m, "params": params });
    let mut line = serde_json::to_string(&req).unwrap();
    line.push('\n');
    stdin.write_all(line.as_bytes()).await.expect("write request");
    stdin.flush().await.expect("flush request");
}

/// Reads stdout lines until `pred` returns `Some`, skipping non-JSON noise.
/// On early EOF (the binary exited), `on_eof` is consulted for captured stderr
/// so a startup/config failure produces an actionable message instead of an
/// opaque "stdout closed".
async fn read_until<R, F, E>(reader: &mut BufReader<ChildStdout>, mut pred: F, on_eof: E) -> R
where
    F: FnMut(&Value, &str) -> Option<R>,
    E: Fn() -> String,
{
    let fut = async {
        let mut buf = String::new();
        loop {
            buf.clear();
            let n = reader.read_line(&mut buf).await.expect("read line");
            if n == 0 {
                panic!(
                    "ACP server closed stdout before producing the expected message.\n\
                     --- drift stderr ---\n{}",
                    on_eof()
                );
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

/// Locates the operator's real `~/.drift/config.yaml`.
fn real_config_path() -> Option<PathBuf> {
    let home = std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok())?;
    let path = PathBuf::from(home).join(".drift").join("config.yaml");
    path.exists().then_some(path)
}

/// Reads the real config and extracts the `agnes` provider mapping node.
/// Panics with setup instructions when it is missing — running this `#[ignore]`
/// test is an explicit opt-in, so we fail loudly rather than skip silently.
fn require_agnes_provider() -> Yaml {
    let path = real_config_path().unwrap_or_else(|| {
        panic!(
            "no ~/.drift/config.yaml found — configure an `agnes` \
             openai-compatible provider before running this test"
        )
    });
    let contents = std::fs::read_to_string(&path).expect("read ~/.drift/config.yaml");
    let root: Yaml = serde_yaml::from_str(&contents).expect("parse ~/.drift/config.yaml");
    root.get("providers")
        .and_then(|p| p.get("agnes"))
        .cloned()
        .unwrap_or_else(|| {
            panic!(
                "config at {path:?} has no `providers.agnes` entry — add an \
                 openai-compatible provider named `agnes` (type, model, \
                 api_key, base_url) to run this test"
            )
        })
}

/// Writes a temp config that pins `agnes` as the default provider, copying the
/// operator's real `agnes` settings so the spawned binary talks to the live API.
fn write_agnes_config(home: &Path, agnes: Yaml) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();

    let mut providers = serde_yaml::Mapping::new();
    providers.insert(Yaml::String("agnes".into()), agnes);
    let mut root = serde_yaml::Mapping::new();
    root.insert(Yaml::String("default_provider".into()), Yaml::String("agnes".into()));
    root.insert(Yaml::String("providers".into()), Yaml::Mapping(providers));

    let yaml = serde_yaml::to_string(&Yaml::Mapping(root)).expect("serialize temp config");
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

/// Spawns `drift acp` with `$HOME` isolated to `home` (which holds the
/// agnes-pinned config). Real API-key env vars still inherit from the parent.
/// stderr is redirected to `stderr_log` so a startup failure is diagnosable.
/// When `stream` is `true`, appends `--stream` to enable SSE streaming mode.
fn spawn_drift(home: &Path, stderr_log: &Path, stream: bool) -> Child {
    let stderr = std::fs::File::create(stderr_log).expect("create stderr log");
    let mut args = vec![
        "--log-level",
        "error",
        "acp",
        "--no-session-persistence",
        "--loop",
        "__e2e_none__",
    ];
    if stream {
        args.push("--stream");
    }
    Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(&args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr))
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift binary")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real network + credentials: requires an `agnes` provider in ~/.drift/config.yaml"]
async fn acp_binary_real_agnes_provider_prompt() {
    // 1. Pull the operator's real `agnes` provider config.
    let agnes = require_agnes_provider();

    // 2. Isolated HOME pinning agnes as the default provider.
    let home = TempDir::new().unwrap();
    write_agnes_config(home.path(), agnes);

    // 3. Spawn the real binary and grab its stdio.
    let stderr_log = home.path().join("drift-stderr.log");
    let read_stderr = || std::fs::read_to_string(&stderr_log).unwrap_or_default();
    let mut child = spawn_drift(home.path(), &stderr_log, false);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    // 4. initialize
    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let init_result: Value = read_until(
        &mut reader,
        |v, _| (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?,
        read_stderr,
    )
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
    let session_result: Value = read_until(
        &mut reader,
        |v, _| (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?,
        read_stderr,
    )
    .await;
    let session_id = session_result["sessionId"]
        .as_str()
        .expect("session/new must return a string sessionId")
        .to_string();
    assert!(!session_id.is_empty(), "sessionId must be non-empty");

    // 6. session/prompt — a constrained prompt so the live reply is predictable.
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "Reply with exactly one word: PONG" }]
        }),
    )
    .await;

    // The assistant text streams as `session/update` notifications; a
    // `PromptResponse` (id=3 result) ends the turn. Real content is
    // non-deterministic, so we assert protocol success + non-empty streamed
    // text rather than an exact string. Accumulate streamed text across
    // updates and watch for the terminating response.
    let mut streamed = String::new();
    let mut saw_stop = false;
    while !saw_stop {
        let (text_chunk, stop): (Option<String>, bool) = read_until(
            &mut reader,
            |v, raw| {
            // Terminating response for our prompt request.
            if v.get("id") == Some(&json!(3)) {
                assert!(
                    v.get("error").is_none(),
                    "session/prompt failed against the live agnes provider: {}",
                    v.get("error").map(|e| e.to_string()).unwrap_or_default()
                );
                if v.get("result").is_some() {
                    return Some((None, true));
                }
            }
            // Any session/update notification carrying assistant text.
            if v.get("method").and_then(|m| m.as_str()) == Some("session/update") {
                let chunk = extract_update_text(v);
                if chunk.as_ref().is_some_and(|c| !c.is_empty()) {
                    return Some((chunk, false));
                }
            }
            // Fallback: capture any line that looks like content for diagnostics.
            let _ = raw;
            None
            },
            read_stderr,
        )
        .await;
        if let Some(chunk) = text_chunk {
            streamed.push_str(&chunk);
        }
        saw_stop |= stop;
    }

    assert!(saw_stop, "session/prompt should return a PromptResponse");
    eprintln!("[agnes reply] ({} chars) {streamed:?}", streamed.len());
    assert!(
        !streamed.trim().is_empty(),
        "the live agnes provider should stream back non-empty assistant text"
    );
    // Soft check: the model was asked to say PONG. Warn (don't fail) on drift,
    // since real models vary in formatting/casing.
    if !streamed.to_ascii_uppercase().contains("PONG") {
        eprintln!(
            "[warn] agnes reply did not contain 'PONG' (model formatting varies): {streamed:?}"
        );
    }

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real network + credentials: requires an `agnes` provider in ~/.drift/config.yaml"]
async fn acp_binary_real_agnes_provider_streaming() {
    // 1. Pull the operator's real `agnes` provider config.
    let agnes = require_agnes_provider();

    // 2. Isolated HOME pinning agnes as the default provider.
    let home = TempDir::new().unwrap();
    write_agnes_config(home.path(), agnes);

    // 3. Spawn the real binary with --stream and grab its stdio.
    let stderr_log = home.path().join("drift-stderr.log");
    let read_stderr = || std::fs::read_to_string(&stderr_log).unwrap_or_default();
    let mut child = spawn_drift(home.path(), &stderr_log, true);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    // 4. initialize
    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let init_result: Value = read_until(
        &mut reader,
        |v, _| (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?,
        read_stderr,
    )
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
    let session_result: Value = read_until(
        &mut reader,
        |v, _| (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?,
        read_stderr,
    )
    .await;
    let session_id = session_result["sessionId"]
        .as_str()
        .expect("session/new must return a string sessionId")
        .to_string();
    assert!(!session_id.is_empty(), "sessionId must be non-empty");

    // 6. session/prompt — constrained prompt so the live reply is predictable.
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "Reply with exactly one word: PONG" }]
        }),
    )
    .await;

    // 7. Accumulate streamed text and count chunk notifications until the
    //    id=3 PromptResponse arrives. In streaming mode the reply should
    //    arrive across more than one `session/update` notification.
    //    Also capture the first UsageUpdate notification for a soft assertion.
    let mut streamed = String::new();
    let mut chunk_count: usize = 0;
    let mut usage_update: Option<Value> = None;
    let mut saw_stop = false;
    while !saw_stop {
        let (text_chunk, usage, stop): (Option<String>, Option<Value>, bool) = read_until(
            &mut reader,
            |v, raw| {
                // Terminating response for our prompt request.
                if v.get("id") == Some(&json!(3)) {
                    assert!(
                        v.get("error").is_none(),
                        "session/prompt failed against the live agnes provider (streaming): {}",
                        v.get("error").map(|e| e.to_string()).unwrap_or_default()
                    );
                    if v.get("result").is_some() {
                        return Some((None, None, true));
                    }
                }
                // Any session/update notification.
                if v.get("method").and_then(|m| m.as_str()) == Some("session/update") {
                    // Check for usage update first.
                    if let Some(u) = extract_usage_update(v) {
                        return Some((None, Some(u), false));
                    }
                    // Carrying assistant text.
                    let chunk = extract_update_text(v);
                    if chunk.as_ref().is_some_and(|c| !c.is_empty()) {
                        return Some((chunk, None, false));
                    }
                }
                let _ = raw;
                None
            },
            read_stderr,
        )
        .await;
        if let Some(chunk) = text_chunk {
            streamed.push_str(&chunk);
            chunk_count += 1;
        }
        if usage_update.is_none() {
            usage_update = usage;
        }
        saw_stop |= stop;
    }

    assert!(saw_stop, "session/prompt should return a PromptResponse");
    eprintln!("[agnes reply] ({} chars, {chunk_count} chunks) {streamed:?}", streamed.len());
    assert!(
        !streamed.trim().is_empty(),
        "the live agnes provider should stream back non-empty assistant text"
    );
    assert!(
        chunk_count > 1,
        "streaming should split the reply across updates, got {chunk_count}"
    );
    if !streamed.to_ascii_uppercase().contains("PONG") {
        eprintln!(
            "[warn] agnes reply did not contain 'PONG' (model formatting varies): {streamed:?}"
        );
    }

    // Soft usage assertion: a real provider should report a positive token total.
    if let Some(usage) = usage_update {
        eprintln!("[agnes usage] {usage}");
        assert!(
            usage["used"].as_u64().unwrap_or(0) > 0,
            "live streaming should report a positive token total"
        );
    } else {
        eprintln!("[warn] no usageUpdate observed from live agnes stream");
    }

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real network + credentials: requires an `agnes` provider in ~/.drift/config.yaml"]
async fn acp_binary_real_agnes_multi_round_tool_calling() {
    // Exercises the NON-streaming multi-cycle tool-calling loop against the live
    // agnes provider. The prompt forces a `file_exists` tool call: the model
    // emits the call (cycle 1), drift executes it and feeds the result back, and
    // the model produces its final answer (cycle 2+). This is the live analogue
    // of the wiremock `acp_binary_drives_multi_cycle_tool_calling_loop` and
    // guards the `last_step()` fix in drift-provider: if tool calls were still
    // read from the whole message history, the re-prompt would keep surfacing
    // the historical call and the loop would error with "Maximum tool iterations
    // (10) exceeded" instead of terminating.
    let agnes = require_agnes_provider();

    let home = TempDir::new().unwrap();
    write_agnes_config(home.path(), agnes);

    let stderr_log = home.path().join("drift-stderr.log");
    let read_stderr = || std::fs::read_to_string(&stderr_log).unwrap_or_default();
    // Non-streaming (stream = false): the path the multi-cycle fix lives in.
    let mut child = spawn_drift(home.path(), &stderr_log, false);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    // initialize
    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let init_result: Value = read_until(
        &mut reader,
        |v, _| (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?,
        read_stderr,
    )
    .await;
    assert_eq!(init_result["protocolVersion"], json!(1));

    // session/new
    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(
        &mut reader,
        |v, _| (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?,
        read_stderr,
    )
    .await;
    let session_id = session_result["sessionId"]
        .as_str()
        .expect("session/new must return a string sessionId")
        .to_string();
    assert!(!session_id.is_empty());

    // session/prompt — explicitly direct the model to use a tool, forcing at
    // least one tool-call round before the final textual answer.
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": [{
                "type": "text",
                "text": "Use the file_exists tool to check whether the path '.' \
                         exists. You MUST call the tool. After you receive the \
                         tool result, reply in one short sentence stating whether \
                         it exists."
            }]
        }),
    )
    .await;

    // Each LLM round-trip emits exactly one UsageUpdate notification (the usage
    // forwarder is active regardless of --stream). A multi-cycle turn therefore
    // produces >= 2 UsageUpdates: one for the tool-call response, one for the
    // final answer. Count them to prove the loop ran multiple rounds.
    let mut streamed = String::new();
    let mut round_trips: usize = 0;
    let mut saw_stop = false;
    while !saw_stop {
        let (text_chunk, is_usage, stop): (Option<String>, bool, bool) = read_until(
            &mut reader,
            |v, raw| {
                if v.get("id") == Some(&json!(3)) {
                    assert!(
                        v.get("error").is_none(),
                        "multi-round prompt failed against live agnes (this is the \
                         regression the last_step fix prevents): {}",
                        v.get("error").map(|e| e.to_string()).unwrap_or_default()
                    );
                    if v.get("result").is_some() {
                        return Some((None, false, true));
                    }
                }
                if v.get("method").and_then(|m| m.as_str()) == Some("session/update") {
                    if extract_usage_update(v).is_some() {
                        return Some((None, true, false));
                    }
                    let chunk = extract_update_text(v);
                    if chunk.as_ref().is_some_and(|c| !c.is_empty()) {
                        return Some((chunk, false, false));
                    }
                }
                let _ = raw;
                None
            },
            read_stderr,
        )
        .await;
        if let Some(chunk) = text_chunk {
            streamed.push_str(&chunk);
        }
        if is_usage {
            round_trips += 1;
        }
        saw_stop |= stop;
    }

    assert!(saw_stop, "session/prompt should return a PromptResponse");
    eprintln!(
        "[agnes multi-round] {round_trips} LLM round-trip(s); reply ({} chars) {streamed:?}",
        streamed.len()
    );
    assert!(
        !streamed.trim().is_empty(),
        "the live agnes provider should produce a non-empty final answer after the tool round"
    );
    // The decisive multi-round assertion: the model called the tool (round 1)
    // then answered (round 2+), so the loop made at least two LLM round-trips
    // and terminated cleanly. Pre-fix, the same scenario looped to the 10-round
    // cap and errored.
    assert!(
        round_trips >= 2,
        "expected >= 2 LLM round-trips (tool call + final answer), got {round_trips}; \
         the live model may not have honored the tool-use instruction"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Extracts a `UsageUpdate` payload from a `session/update` notification.
///
/// The `SessionUpdate` enum serialises with `"sessionUpdate": "usage_update"` as
/// the discriminator (tag = "sessionUpdate", rename_all = "snake_case"). Returns
/// the full update object (which contains `used`, `size`, `_meta`) when present.
fn extract_usage_update(v: &Value) -> Option<Value> {
    let params = v.get("params")?;
    let update = params.get("update").unwrap_or(params);
    if update.get("sessionUpdate").and_then(|t| t.as_str()) == Some("usage_update") {
        Some(update.clone())
    } else {
        None
    }
}

/// Best-effort extraction of assistant text from a `session/update` notification.
/// ACP nests the chunk under `params.update`; the text field name varies by
/// update kind, so we scan common shapes and fall back to any string `text`.
fn extract_update_text(v: &Value) -> Option<String> {
    let params = v.get("params")?;
    let update = params.get("update").unwrap_or(params);
    // Common: { content: { type: "text", text: "..." } }
    if let Some(t) = update.get("content").and_then(|c| c.get("text")).and_then(|t| t.as_str()) {
        return Some(t.to_string());
    }
    // Common: { text: "..." } directly on the update.
    if let Some(t) = update.get("text").and_then(|t| t.as_str()) {
        return Some(t.to_string());
    }
    // Common: { content: "..." } as a bare string.
    if let Some(t) = update.get("content").and_then(|t| t.as_str()) {
        return Some(t.to_string());
    }
    None
}
