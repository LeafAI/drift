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
fn spawn_drift(home: &Path, stderr_log: &Path) -> Child {
    let stderr = std::fs::File::create(stderr_log).expect("create stderr log");
    Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--no-session-persistence", "--loop", "__e2e_none__"])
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
    let mut child = spawn_drift(home.path(), &stderr_log);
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
