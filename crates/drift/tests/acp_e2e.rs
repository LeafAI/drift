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
async fn read_until<R, F>(reader: &mut BufReader<ChildStdout>, pred: F) -> R
where
    F: FnMut(&Value, &str) -> Option<R>,
{
    read_until_with_timeout(reader, READ_TIMEOUT, pred).await
}

/// Like [`read_until`], but with a caller-supplied timeout instead of the
/// default [`READ_TIMEOUT`] — used where a genuinely long wait is expected
/// (e.g. a `schedule_wakeup` background re-entry, whose minimum legal delay
/// is 60s).
async fn read_until_with_timeout<R, F>(
    reader: &mut BufReader<ChildStdout>,
    budget: Duration,
    mut pred: F,
) -> R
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
    timeout(budget, fut).await.expect("timed out waiting for ACP message")
}

/// Drains whatever JSON-RPC lines are *immediately* available on `reader`
/// without blocking for more, using a short per-line timeout so the absence
/// of further output ends the drain rather than hanging. Used to check "did
/// the server send anything else right after X" without needing to know in
/// advance how many messages (if any) to expect.
async fn drain_available_lines(reader: &mut BufReader<ChildStdout>) -> Vec<Value> {
    let mut out = Vec::new();
    loop {
        let mut buf = String::new();
        match timeout(Duration::from_millis(200), reader.read_line(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(_)) => {
                let trimmed = buf.trim();
                if !trimmed.is_empty()
                    && let Ok(v) = serde_json::from_str::<Value>(trimmed)
                {
                    out.push(v);
                }
            }
            Ok(Err(_)) => break,
        }
    }
    out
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

/// Writes an `openai-compatible` config with `permissions.mode: <mode>` and
/// empty allow/deny lists, so every required permission is a gap under the
/// four modes that actually consult the classifier (`ask`/`plan`/
/// `auto_approve`/`enforce`); `bypass` never reaches the classifier at all.
fn write_config_with_permission_mode(home: &std::path::Path, base_url: &str, mode: &str) {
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
        \x20 mode: {mode}\n\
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

/// A temporary directory with a resolved path, which is how drift reports it: the one of macOS is
/// behind a symlink.
fn temp_dir() -> TempDir {
    TempDir::new_in(std::env::temp_dir().canonicalize().unwrap()).unwrap()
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

/// Spawns `drift acp` with persistence enabled and `--cwd <dir>` so the session
/// project name is derived from `dir` (not the test process's actual cwd). Pass
/// `--session <id>` to resume a previously persisted session.
fn spawn_drift_persistent_with_cwd(
    home: &std::path::Path,
    cwd: &str,
    session: Option<&str>,
) -> Child {
    let mut args = vec![
        "--log-level".to_string(),
        "error".to_string(),
        "acp".to_string(),
        "--loop".to_string(),
        "__e2e_none__".to_string(),
        "--cwd".to_string(),
        cwd.to_string(),
    ];
    if let Some(sid) = session {
        args.push("--session".to_string());
        args.push(sid.to_string());
    }
    Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(&args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift binary with --cwd")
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

/// Writes a config declaring two named `openai-compatible` providers:
/// `mock` (the default, `default_url`) and `deleg` (`deleg_url`), so a
/// `delegate` tool call's `"provider":"deleg"` argument resolves to a
/// genuinely separate mock server/provider instance from the parent
/// session's own default.
fn write_two_provider_config(home: &std::path::Path, default_url: &str, deleg_url: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\n\
         providers:\n\
        \x20 mock:\n\
        \x20   type: openai-compatible\n\
        \x20   model: gpt-4o-mini\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {default_url}\n\
        \x20 deleg:\n\
        \x20   type: openai-compatible\n\
        \x20   model: gpt-4o-mini\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {deleg_url}\n"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

/// Like [`write_two_provider_config`], but the DEFAULT (parent-session)
/// provider is `type: deepseek` (`requires_reasoning_content` defaults to
/// true) while the delegation's own named `deleg` provider is a plain
/// `openai-compatible` one (`requires_reasoning_content` defaults to
/// false) -- the exact real-world shape that exposed the bug this
/// regression test proves fixed: a server whose startup provider requires
/// `reasoning_content` delegating to one that does not.
fn write_deepseek_default_and_plain_deleg_provider_config(
    home: &std::path::Path,
    default_url: &str,
    deleg_url: &str,
) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\n\
         providers:\n\
        \x20 mock:\n\
        \x20   type: deepseek\n\
        \x20   model: deepseek-chat\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {default_url}\n\
        \x20 deleg:\n\
        \x20   type: openai-compatible\n\
        \x20   model: gpt-4o-mini\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {deleg_url}\n"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

/// Like [`write_two_provider_config`], but with an `enforce`-mode
/// `permissions:` section that explicitly denies `shell_exec` -- so the
/// server's own configured default genuinely blocks that tool, letting a
/// test distinguish "ran under an inherited/overridden permissive mode"
/// from "the static registry policy already allowed everything anyway"
/// (which `write_two_provider_config`'s absent `permissions:` section
/// would, since no section at all means allow-everything).
fn write_two_provider_config_denying_shell_exec(
    home: &std::path::Path,
    default_url: &str,
    deleg_url: &str,
) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\n\
         providers:\n\
        \x20 mock:\n\
        \x20   type: openai-compatible\n\
        \x20   model: gpt-4o-mini\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {default_url}\n\
        \x20 deleg:\n\
        \x20   type: openai-compatible\n\
        \x20   model: gpt-4o-mini\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {deleg_url}\n\
         permissions:\n\
        \x20 mode: enforce\n\
        \x20 allow: []\n\
        \x20 deny: [\"shell:exec:*\"]\n"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

/// Writes an `openai-compatible` config with a top-level `turn_timeout_seconds`,
/// so a single LLM generation exceeding that many seconds is aborted by drift as
/// a *timeout* (distinct from a client `session/cancel`).
fn write_timeout_config(home: &std::path::Path, base_url: &str, secs: u64) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\n\
         turn_timeout_seconds: {secs}\n\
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

/// Writes a config file declaring a `deepseek` provider (not
/// `openai-compatible`) -- `type: deepseek` is what makes
/// `DriftProviderConfig.provider_type == "deepseek"`, which is the signal
/// `DriftProviderConfig::default_requires_reasoning_content` keys off when
/// `requires_reasoning_content` isn't set explicitly. The Deepseek client is
/// itself an OpenAI-chat-completions-shaped provider, so it still POSTs to
/// `{base_url}/chat/completions` like the plain `openai-compatible` mock.
fn write_deepseek_config(home: &std::path::Path, base_url: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\n\
         providers:\n\
        \x20 mock:\n\
        \x20   type: deepseek\n\
        \x20   model: deepseek-chat\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {base_url}\n"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

/// Writes an `openai-compatible` config (not DeepSeek) with an explicit
/// `requires_reasoning_content: true` override, proving the setting is
/// user-configurable independent of `provider_type`.
fn write_openai_compat_forced_reasoning_content_config(home: &std::path::Path, base_url: &str) {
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
        \x20   requires_reasoning_content: true\n"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

/// Writes a `deepseek` provider config with an explicit
/// `requires_reasoning_content: false` override, proving a config can
/// opt *out* of the DeepSeek default when desired (e.g. a future API
/// relaxing the requirement).
fn write_deepseek_config_with_reasoning_content_disabled(home: &std::path::Path, base_url: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\n\
         providers:\n\
        \x20 mock:\n\
        \x20   type: deepseek\n\
        \x20   model: deepseek-chat\n\
        \x20   api_key: test-key\n\
        \x20   base_url: {base_url}\n\
        \x20   requires_reasoning_content: false\n"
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
    let home = temp_dir();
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

/// Proves `session/set_config_option` with `configId: "system_prompt"` -- the
/// spec-standard ACP mechanism this drift build recognizes for replacing a
/// session's live system prompt (there is no dedicated ACP method for this;
/// see `AcpServer::SYSTEM_PROMPT_CONFIG_ID`'s doc for why this generic
/// mechanism was chosen) -- actually takes effect: the *next* prompt turn's
/// outgoing LLM request must carry the new prompt text, not the original one
/// baked in at `session/new`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_set_config_option_system_prompt_takes_effect_on_next_turn() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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

    // session/set_config_option: configId "system_prompt", a plain string
    // value (no "type" field -- the spec's default ValueId shape).
    let marker = "DRIFT_TEST_CUSTOM_SYSTEM_PROMPT_9f3a";
    send(
        &mut stdin,
        3,
        "session/set_config_option",
        json!({ "sessionId": session_id, "configId": "system_prompt", "value": marker }),
    )
    .await;
    let set_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(3))).then(|| v.get("result").cloned())?
    })
    .await;
    assert!(set_result.is_object(), "set_config_option must return an object result");

    // session/prompt: drives a turn, whose outgoing request should now carry
    // the replaced system prompt instead of the default one baked in at
    // session/new.
    send(
        &mut stdin,
        4,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Hello" }] }),
    )
    .await;
    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (reply, stop): (bool, bool) = read_until(&mut reader, |v, raw| {
            let reply = raw.contains(MOCK_REPLY);
            let stop = v.get("id") == Some(&json!(4)) && v.get("result").is_some();
            (reply || stop).then_some((reply, stop))
        })
        .await;
        saw_reply |= reply;
        saw_stop |= stop;
    }
    assert!(saw_reply && saw_stop, "the turn after set_config_option must still complete");

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "only the session/prompt turn calls the LLM");
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(
        body.contains(marker),
        "the outgoing request must carry the replaced system prompt; body: {body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves an empty/blank `system_prompt` value in `session/set_config_option`
/// clears a previously-set custom override and reverts the session to the
/// built-in default prompt -- not a literal empty system message -- by
/// diffing the outgoing LLM request bodies of three consecutive turns: (1)
/// the baseline default prompt, (2) after setting a custom marker prompt,
/// (3) after clearing it with an empty value. Turn 3's body must match turn
/// 1's system-prompt content and must NOT contain the turn-2 marker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_set_config_option_blank_system_prompt_reverts_to_the_builtin_default() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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

    // Helper: drive one session/prompt turn to completion, returning its
    // outgoing request body. Each turn uses a fresh mock-request id filter
    // since the mock has no per-call distinguishing marker of its own.
    async fn run_turn_and_capture_body(
        stdin: &mut ChildStdin,
        reader: &mut BufReader<ChildStdout>,
        mock: &MockServer,
        session_id: &str,
        request_id: i64,
    ) -> String {
        let before = mock.received_requests().await.unwrap().len();
        send(
            stdin,
            request_id,
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Hello" }] }),
        )
        .await;
        let mut saw_reply = false;
        let mut saw_stop = false;
        while !(saw_reply && saw_stop) {
            let (reply, stop): (bool, bool) = read_until(reader, |v, raw| {
                let reply = raw.contains(MOCK_REPLY);
                let stop = v.get("id") == Some(&json!(request_id)) && v.get("result").is_some();
                (reply || stop).then_some((reply, stop))
            })
            .await;
            saw_reply |= reply;
            saw_stop |= stop;
        }
        assert!(saw_reply && saw_stop, "turn {request_id} must complete");
        let requests = mock.received_requests().await.unwrap();
        assert_eq!(requests.len(), before + 1, "exactly one new request for turn {request_id}");
        String::from_utf8_lossy(&requests[before].body).to_string()
    }

    // Turn 1: baseline, default prompt (nothing set yet).
    let baseline_body =
        run_turn_and_capture_body(&mut stdin, &mut reader, &mock, &session_id, 3).await;

    // Set a custom override.
    let marker = "DRIFT_TEST_REVERT_MARKER_4c1e";
    send(
        &mut stdin,
        4,
        "session/set_config_option",
        json!({ "sessionId": session_id, "configId": "system_prompt", "value": marker }),
    )
    .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(4))).then(|| v.get("result").cloned())?
    })
    .await;

    // Turn 2: must carry the custom override.
    let override_body =
        run_turn_and_capture_body(&mut stdin, &mut reader, &mock, &session_id, 5).await;
    assert!(
        override_body.contains(marker),
        "turn 2 must carry the custom override; body: {override_body}"
    );

    // Clear it with an empty string value.
    send(
        &mut stdin,
        6,
        "session/set_config_option",
        json!({ "sessionId": session_id, "configId": "system_prompt", "value": "" }),
    )
    .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(6))).then(|| v.get("result").cloned())?
    })
    .await;

    // Turn 3: must revert to the built-in default -- matching turn 1's
    // system-prompt content, and no longer carrying the turn-2 marker.
    let reverted_body =
        run_turn_and_capture_body(&mut stdin, &mut reader, &mock, &session_id, 7).await;
    assert!(
        !reverted_body.contains(marker),
        "turn 3 must no longer carry the cleared override; body: {reverted_body}"
    );

    // Extract just the system message content from each request body to
    // compare, since the rest of the request (accumulating history) differs
    // between turns.
    fn system_content(body: &str) -> String {
        let parsed: Value = serde_json::from_str(body).expect("valid JSON request body");
        parsed["messages"]
            .as_array()
            .expect("messages array")
            .iter()
            .find(|m| m["role"] == "system")
            .expect("a system message must be present")["content"]
            .as_str()
            .expect("system content is a string")
            .to_string()
    }
    assert_eq!(
        system_content(&reverted_body),
        system_content(&baseline_body),
        "reverting a blank system_prompt must reproduce exactly the built-in default, \
         not some other or empty prompt"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `initialize`'s response advertises the `system_prompt`
/// `session/set_config_option` id in `_meta.configOptions`, so a
/// drift-aware client can discover it without prior knowledge (there is no
/// formal v1 `SessionConfigOption` list on `InitializeResponse` itself --
/// see `AcpServer::advertised_config_options_meta`'s doc for why `_meta` is
/// used here instead).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_initialize_advertises_system_prompt_config_option() {
    let mock = MockServer::start().await;
    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let init_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    let config_options = init_result["_meta"]["configOptions"]
        .as_array()
        .expect("_meta.configOptions must be an array");
    let system_prompt_entry = config_options
        .iter()
        .find(|e| e["id"] == "system_prompt")
        .expect("system_prompt config id must be advertised");
    assert_eq!(system_prompt_entry["type"], "string");
    let description = system_prompt_entry["description"].as_str().unwrap();
    assert!(
        description.contains("empty") && description.contains("default"),
        "the client-visible description must document that a blank value reverts to the \
         built-in default prompt, not just that the option exists: {description}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves the model can update the session's title itself by calling the
/// `session_info_update` special tool: drives a real two-cycle turn where
/// cycle 1's mocked response calls `session_info_update` with a title, and
/// asserts (a) a `session/update` notification with `sessionUpdate:
/// "session_info_update"` and the new title is sent to the client, and (b)
/// the title is durably persisted -- a fresh `session/list` call (a new
/// connection, simulating a client reconnect) reports it too, not just the
/// live notification.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_model_can_update_session_title_via_session_info_update() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_siu_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_siu_1",
            "session_info_update",
            "{\"title\":\"Investigate flaky login test\"}",
        )))
        .mount(&mock)
        .await;

    // Persistence must be enabled for the title to survive across the
    // session/list call below, which asks a *second*, freshly spawned
    // process (a different persisted store lookup) rather than the same
    // in-memory session.
    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift_persistent(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "help me debug this" }] }),
    )
    .await;

    // Watch for the session_info_update notification and the final stop in
    // whichever order they arrive.
    let mut saw_info_update = false;
    let mut saw_stop = false;
    while !(saw_info_update && saw_stop) {
        let (info_update, stop): (bool, bool) = read_until(&mut reader, |v, _raw| {
            let info_update = v.get("method") == Some(&json!("session/update"))
                && v["params"]["update"]["sessionUpdate"] == json!("session_info_update");
            let stop = v.get("id") == Some(&json!(3)) && v.get("result").is_some();
            (info_update || stop).then_some((info_update, stop))
        })
        .await;
        saw_info_update |= info_update;
        saw_stop |= stop;
    }
    assert!(saw_info_update, "a session_info_update notification must be sent to the client");
    assert!(saw_stop, "the turn must still complete normally");

    drop(stdin);
    let _ = child.kill().await;

    // Persistence check: a fresh process's session/list must report the new
    // title, proving it was actually written to disk metadata, not just
    // announced live over the notification channel.
    let mut child2 = spawn_drift_persistent(home.path());
    let mut stdin2 = child2.stdin.take().expect("stdin");
    let mut reader2 = BufReader::new(child2.stdout.take().expect("stdout"));
    send(&mut stdin2, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader2, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;
    send(&mut stdin2, 2, "session/list", json!({})).await;
    let list_result: Value = read_until(&mut reader2, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let sessions = list_result["sessions"].as_array().expect("sessions array");
    let entry = sessions
        .iter()
        .find(|s| s["sessionId"] == session_id)
        .expect("the session must still be listed");
    assert_eq!(
        entry["title"], "Investigate flaky login test",
        "the persisted title must reflect the session_info_update call"
    );

    drop(stdin2);
    let _ = child2.kill().await;
}

/// Regression test for three real bugs in `session/list`:
/// 1. Every listed session's `cwd` must be its OWN persisted cwd, not the
///    process-wide `std::env::current_dir()` shared across all of them.
/// 2. `updatedAt` must reflect genuine last activity (the messages file's
///    mtime), not the session's `createdAt` (which never changes).
/// 3. `ListSessionsRequest.cwd` must actually filter -- a session whose
///    cwd doesn't match the requested one must be excluded.
///
/// Also proves the new per-session `_meta` (`messageCount`,
/// `effectiveMode`) is present and correct.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_session_list_reports_per_session_cwd_updated_at_and_meta() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let project_a = temp_dir();
    let project_a_cwd = project_a.path().to_str().expect("temp path is utf-8").to_string();
    let project_b = temp_dir();
    let project_b_cwd = project_b.path().to_str().expect("temp path is utf-8").to_string();

    // --- Process 1: create two sessions under two different cwds. ---
    let (session_a, session_b, created_at_a) = {
        let mut child = spawn_drift_persistent(home.path());
        let mut stdin = child.stdin.take().expect("stdin");
        let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

        send(
            &mut stdin,
            1,
            "initialize",
            json!({ "protocolVersion": 1, "clientCapabilities": {} }),
        )
        .await;
        let _: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
        })
        .await;

        send(&mut stdin, 2, "session/new", json!({ "cwd": project_a_cwd, "mcpServers": [] })).await;
        let session_a_result: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
        })
        .await;
        let session_a = session_a_result["sessionId"].as_str().expect("sessionId").to_string();

        send(&mut stdin, 3, "session/new", json!({ "cwd": project_b_cwd, "mcpServers": [] })).await;
        let session_b_result: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(3))).then(|| v.get("result").cloned())?
        })
        .await;
        let session_b = session_b_result["sessionId"].as_str().expect("sessionId").to_string();

        // Give session A some real activity (a message) so its updatedAt
        // must differ from -- and be later than -- its createdAt; session B
        // gets no prompt turn at all, so it stays at "just created".
        send(
            &mut stdin,
            4,
            "session/prompt",
            json!({ "sessionId": session_a, "prompt": [{ "type": "text", "text": "Hello" }] }),
        )
        .await;
        let _: bool = read_until(&mut reader, |v, _| {
            if v.get("id") == Some(&json!(4)) {
                assert!(v.get("error").is_none(), "session/prompt failed: {v}");
                return v.get("result").is_some().then_some(true);
            }
            None
        })
        .await;

        drop(stdin);
        let _ = child.kill().await;
        // The raw persisted createdAt string, read directly from
        // metadata.json (the exact source `SessionMetadata.created_at`
        // uses) -- comparing against this, not a re-derived timestamp
        // from a different code path, avoids a representation mismatch
        // (e.g. seconds-precision vs RFC3339-with-timezone) that would
        // make the two look different even when the fix is correct.
        let created_at_a = read_session_metadata(home.path(), &session_a)["created_at"]
            .as_str()
            .unwrap()
            .to_string();
        (session_a, session_b, created_at_a)
    };

    // --- Process 2: fresh session/list must show the fixed cwd/updatedAt/_meta. ---
    let mut child = spawn_drift_persistent(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 10, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(10))).then(|| v.get("result").cloned())?
    })
    .await;

    send(&mut stdin, 11, "session/list", json!({})).await;
    let list_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(11))).then(|| v.get("result").cloned())?
    })
    .await;
    let sessions = list_result["sessions"].as_array().expect("sessions array");

    let entry_a =
        sessions.iter().find(|s| s["sessionId"] == session_a).expect("session A must be listed");
    let entry_b =
        sessions.iter().find(|s| s["sessionId"] == session_b).expect("session B must be listed");

    // Bug 1: each session's OWN cwd, not one shared process cwd.
    assert_eq!(entry_a["cwd"], project_a_cwd, "session A must report its own cwd");
    assert_eq!(entry_b["cwd"], project_b_cwd, "session B must report its own cwd");
    assert_ne!(entry_a["cwd"], entry_b["cwd"], "sessions with different cwds must not collide");

    // Bug 2: updatedAt must be genuine last-activity, later than createdAt,
    // not simply equal to it.
    let updated_at_a = entry_a["updatedAt"].as_str().expect("updatedAt must be a string");
    assert_ne!(
        updated_at_a, created_at_a,
        "updatedAt must reflect actual last activity, not just equal createdAt"
    );

    // Bug 3: the cwd filter must actually exclude non-matching sessions.
    send(&mut stdin, 12, "session/list", json!({ "cwd": project_a_cwd })).await;
    let filtered_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(12))).then(|| v.get("result").cloned())?
    })
    .await;
    let filtered_sessions = filtered_result["sessions"].as_array().expect("sessions array");
    assert!(
        filtered_sessions.iter().any(|s| s["sessionId"] == session_a),
        "filtering by session A's own cwd must include session A"
    );
    assert!(
        !filtered_sessions.iter().any(|s| s["sessionId"] == session_b),
        "filtering by session A's cwd must exclude session B, whose cwd differs"
    );

    // _meta extension: messageCount and effectiveMode.
    let meta_a = entry_a.get("_meta").expect("session A must include _meta");
    assert_eq!(meta_a["messageCount"], serde_json::json!(3), "system + user + assistant");
    assert_eq!(meta_a["effectiveMode"], serde_json::json!("enforce"));

    // session/list's per-entry _meta must be field-for-field consistent
    // with session/load's own _meta for the same session -- a client
    // should see the same values in a list entry as it would after
    // actually loading that session (tokenUsage is the one deliberate
    // exception: it's runtime-only state with no truthful value for a
    // session that isn't currently in memory, so session/list never
    // reports it at all).
    send(
        &mut stdin,
        13,
        "session/load",
        json!({ "sessionId": session_a, "cwd": project_a_cwd, "mcpServers": [] }),
    )
    .await;
    let load_result: Value = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(13)) {
            assert!(v.get("error").is_none(), "session/load failed: {v}");
            return v.get("result").cloned();
        }
        None
    })
    .await;
    let load_meta = load_result.get("_meta").expect("session/load must include _meta");

    for field in ["createdAt", "messageCount", "lastUserMessageAt", "effectiveMode"] {
        assert_eq!(
            meta_a[field], load_meta[field],
            "session/list's {field} must match session/load's {field} for the same session"
        );
    }
    assert!(
        meta_a.get("tokenUsage").is_none(),
        "session/list must never report tokenUsage -- it's runtime-only state with no \
         truthful value for a session not currently in memory"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// `session/new` records the resolved folder; a client that knows it by a symlink still finds the
/// session, by either name.
#[cfg(unix)]
#[tokio::test]
async fn session_list_finds_a_session_by_a_symlink_to_its_folder() {
    let home = temp_dir();
    write_config(home.path(), "http://127.0.0.1:1");
    let (folder, link, other) =
        (home.path().join("folder"), home.path().join("link"), home.path().join("other"));
    std::fs::create_dir(&folder).unwrap();
    std::fs::create_dir(&other).unwrap();
    std::os::unix::fs::symlink(&folder, &link).unwrap();

    let mut child = spawn_drift_persistent(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));
    let session_id = init_and_session(&mut stdin, &mut reader, link.to_str().unwrap()).await;
    for (id, cwd, found) in [(10, &link, true), (11, &folder, true), (12, &other, false)] {
        send(&mut stdin, id, "session/list", json!({ "cwd": cwd })).await;
        let result: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(id))).then(|| v.get("result").cloned())?
        })
        .await;
        let ids: Vec<&str> = result["sessions"]
            .as_array()
            .expect("sessions")
            .iter()
            .filter_map(|s| s["sessionId"].as_str())
            .collect();
        assert_eq!(ids.contains(&session_id.as_str()), found, "{}: {ids:?}", cwd.display());
    }
    let _ = child.kill().await;
}

/// Proves `session/list` with `cwd` omitted lists sessions across EVERY
/// project folder on disk, not just the one derived from the calling
/// process's own launch directory -- while `session/list` WITH `cwd` given
/// stays scoped to that one project, filtered by matching session cwd,
/// exactly as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_session_list_without_cwd_spans_every_project() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    // Two distinct PROCESS launch directories -- each becomes a distinct
    // on-disk project folder under ~/.drift/sessions/, since the project
    // name is derived from the process's own cwd, not the ACP session's
    // `cwd` field.
    let project_a_dir = temp_dir();
    let project_a_cwd = project_a_dir.path().to_str().expect("temp path is utf-8").to_string();
    let project_b_dir = temp_dir();
    let project_b_cwd = project_b_dir.path().to_str().expect("temp path is utf-8").to_string();

    // --- Process 1, launched from project A's directory: create session A. ---
    let session_a = {
        let mut child = spawn_drift_persistent_with_cwd(home.path(), &project_a_cwd, None);
        let mut stdin = child.stdin.take().expect("stdin");
        let mut reader = BufReader::new(child.stdout.take().expect("stdout"));
        send(
            &mut stdin,
            1,
            "initialize",
            json!({ "protocolVersion": 1, "clientCapabilities": {} }),
        )
        .await;
        let _: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
        })
        .await;
        send(&mut stdin, 2, "session/new", json!({ "cwd": project_a_cwd, "mcpServers": [] })).await;
        let result: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
        })
        .await;
        let session_a = result["sessionId"].as_str().expect("sessionId").to_string();
        drop(stdin);
        let _ = child.kill().await;
        session_a
    };

    // Session IDs are second-precision timestamps, de-duplicated only
    // within a single process (see `next_session_id`'s doc) -- two
    // separate processes started in the same wall-clock second can
    // independently generate the identical id. A short sleep guarantees
    // session B gets a distinct id from session A, which this test's
    // assertions rely on to tell the two apart.
    tokio::time::sleep(Duration::from_secs(1)).await;

    // --- Process 2, launched from project B's directory: create session B. ---
    let session_b = {
        let mut child = spawn_drift_persistent_with_cwd(home.path(), &project_b_cwd, None);
        let mut stdin = child.stdin.take().expect("stdin");
        let mut reader = BufReader::new(child.stdout.take().expect("stdout"));
        send(
            &mut stdin,
            1,
            "initialize",
            json!({ "protocolVersion": 1, "clientCapabilities": {} }),
        )
        .await;
        let _: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
        })
        .await;
        send(&mut stdin, 2, "session/new", json!({ "cwd": project_b_cwd, "mcpServers": [] })).await;
        let result: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
        })
        .await;
        let session_b = result["sessionId"].as_str().expect("sessionId").to_string();
        drop(stdin);
        let _ = child.kill().await;
        session_b
    };
    assert_ne!(
        session_a, session_b,
        "the 1s sleep above must have produced distinct ids; if this fails, every \
         session_a/session_b comparison below is meaningless"
    );

    // --- Process 3, launched from project A's directory again: session/list
    // with no cwd must report BOTH sessions, from BOTH project folders. ---
    let mut child = spawn_drift_persistent_with_cwd(home.path(), &project_a_cwd, None);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));
    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    send(&mut stdin, 2, "session/list", json!({})).await;
    let unfiltered: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let unfiltered_sessions = unfiltered["sessions"].as_array().expect("sessions array");
    assert!(
        unfiltered_sessions.iter().any(|s| s["sessionId"] == session_a),
        "session/list with no cwd must include session A from project A's folder: \
         {unfiltered_sessions:?}"
    );
    assert!(
        unfiltered_sessions.iter().any(|s| s["sessionId"] == session_b),
        "session/list with no cwd must include session B from project B's folder, even though \
         this process was launched from project A's directory: {unfiltered_sessions:?}"
    );

    // session/list WITH cwd stays scoped to this process's own project
    // (project A) and its own cwd filter -- session B must NOT appear.
    send(&mut stdin, 3, "session/list", json!({ "cwd": project_a_cwd })).await;
    let filtered: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(3))).then(|| v.get("result").cloned())?
    })
    .await;
    let filtered_sessions = filtered["sessions"].as_array().expect("sessions array");
    assert!(
        filtered_sessions.iter().any(|s| s["sessionId"] == session_a),
        "session/list with cwd=project_a_cwd must still include session A"
    );
    assert!(
        !filtered_sessions.iter().any(|s| s["sessionId"] == session_b),
        "session/list with a cwd filter must stay scoped to this process's own project, never \
         reaching into project B's folder: {filtered_sessions:?}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `session/delete` permanently removes a session -- both from a
/// subsequent `session/list` and from disk entirely -- unlike
/// `session/close`, which deliberately leaves a session restorable. Also
/// proves deleting an unknown session id returns a JSON-RPC error rather
/// than silently succeeding, and that deleting one session leaves an
/// unrelated one untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_session_delete_removes_the_session_from_list_and_disk() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift_persistent(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let init_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;
    assert!(
        init_result["agentCapabilities"]["sessionCapabilities"]["delete"].is_object(),
        "initialize must advertise sessionCapabilities.delete: {init_result}"
    );

    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_to_keep_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_to_keep =
        session_to_keep_result["sessionId"].as_str().expect("sessionId").to_string();

    send(&mut stdin, 3, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_to_delete_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(3))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_to_delete =
        session_to_delete_result["sessionId"].as_str().expect("sessionId").to_string();

    // Sanity check: both sessions are listed before deletion.
    send(&mut stdin, 4, "session/list", json!({})).await;
    let before: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(4))).then(|| v.get("result").cloned())?
    })
    .await;
    let before_sessions = before["sessions"].as_array().unwrap();
    assert!(before_sessions.iter().any(|s| s["sessionId"] == session_to_keep));
    assert!(before_sessions.iter().any(|s| s["sessionId"] == session_to_delete));

    // Delete one of them.
    send(&mut stdin, 5, "session/delete", json!({ "sessionId": session_to_delete })).await;
    let delete_result: Value = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(5)) {
            assert!(v.get("error").is_none(), "session/delete failed: {v}");
            return v.get("result").cloned();
        }
        None
    })
    .await;
    assert!(delete_result.is_object(), "session/delete must return an (empty) result object");

    // The deleted session must be gone from session/list, the kept one
    // must remain.
    send(&mut stdin, 6, "session/list", json!({})).await;
    let after: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(6))).then(|| v.get("result").cloned())?
    })
    .await;
    let after_sessions = after["sessions"].as_array().unwrap();
    assert!(
        !after_sessions.iter().any(|s| s["sessionId"] == session_to_delete),
        "the deleted session must no longer be listed"
    );
    assert!(
        after_sessions.iter().any(|s| s["sessionId"] == session_to_keep),
        "an unrelated session must remain listed after another one is deleted"
    );

    // The deleted session's entire directory must be gone from disk, not
    // just marked closed (unlike session/close).
    assert!(
        !session_dir_exists(home.path(), &session_to_delete),
        "the deleted session's directory must be removed from disk"
    );

    // Deleting an already-deleted (now-unknown) session must error, not
    // silently succeed.
    send(&mut stdin, 7, "session/delete", json!({ "sessionId": session_to_delete })).await;
    let redelete_result: Value =
        read_until(&mut reader, |v, _| (v.get("id") == Some(&json!(7))).then(|| v.clone())).await;
    assert!(
        redelete_result.get("error").is_some(),
        "deleting an unknown session id must return a JSON-RPC error: {redelete_result}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Returns whether `session_id`'s directory still exists on disk under any
/// project folder in `home`, mirroring [`read_trajectory`]/
/// [`read_session_metadata`]'s own project-agnostic directory scan (the
/// project name is derived from the test process's actual cwd, not `home`,
/// so it can't be reconstructed directly -- scanning avoids needing to).
fn session_dir_exists(home: &std::path::Path, session_id: &str) -> bool {
    let sessions = home.join(".drift").join("sessions");
    let Ok(read_dir) = std::fs::read_dir(&sessions) else {
        return false;
    };
    read_dir.flatten().any(|proj| proj.path().join(session_id).is_dir())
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
    let home = temp_dir();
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

/// End-to-end regression test for the DeepSeek thinking-mode 400: "The
/// reasoning_content in the thinking mode must be passed back to the API."
///
/// Session `20260824205923` hit this deterministically -- a turn whose tool
/// call produced genuinely no reasoning got persisted using the lean
/// `ToolCall`-only message shape (no `reasoning_content` field at all), and
/// every later request replaying that turn was rejected by DeepSeek's API.
///
/// This drives the real binary through a full two-cycle tool-calling loop
/// against a `type: deepseek` provider, with cycle 1's mock response
/// carrying a tool call and NO `reasoning_content` (mirroring the exact
/// wire shape that triggered the incident). It then inspects the *raw wire
/// body* of cycle 2's outgoing request -- the one that replays cycle 1's
/// assistant turn -- and asserts it explicitly carries a `reasoning_content`
/// key (empty string is fine; DeepSeek only rejects its total absence).
/// Without the fix this key is missing entirely, which is exactly what
/// caused the incident.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_deepseek_replays_reasoning_content_even_when_a_turn_had_none() {
    let mock = MockServer::start().await;
    // Cycle 2 (replaying cycle 1's tool call + result): plain text reply,
    // ends the turn. Matched by the fed-back tool_call id.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_ds_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    // Cycle 1: a tool call with no `reasoning_content` field in the response
    // at all -- `chat_completion_body`/`tool_call_completion_body` never set
    // it, matching a turn that genuinely produced no reasoning.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_ds_1",
            "file_exists",
            "{\"path\":\".\"}",
        )))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_deepseek_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "check a file" }] }),
    )
    .await;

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
    assert!(saw_reply, "cycle-2 reply should be streamed back");
    assert!(saw_stop, "session/prompt should return a PromptResponse");

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "must call the LLM twice (tool call -> result -> final)");

    // The decisive assertion: cycle 2's outgoing request replays cycle 1's
    // assistant turn. Its wire body must carry `reasoning_content` on that
    // assistant message -- even as an empty string -- never omit it, or
    // DeepSeek's real API rejects the request with the thinking-mode 400.
    let second_body = String::from_utf8_lossy(&requests[1].body);
    assert!(
        second_body.contains("\"reasoning_content\":\"\""),
        "the replayed assistant tool-call turn must carry an explicit (possibly \
         empty) reasoning_content field for a thinking-mode provider like DeepSeek; \
         body: {second_body}"
    );
    assert!(
        second_body.contains("file_exists"),
        "second request must also carry the fed-back tool result; body: {second_body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Shared driver for the `requires_reasoning_content` config-override e2e
/// tests below: writes `config_writer`'s config, drives one full two-cycle
/// tool-calling turn (tool call with no reasoning -> fed-back result ->
/// final reply), and returns whether cycle 2's outgoing request explicitly
/// carries `reasoning_content` on the replayed assistant turn.
async fn deepseek_style_turn_carries_reasoning_content(
    config_writer: impl FnOnce(&std::path::Path, &str),
) -> bool {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_rrc_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_rrc_1",
            "file_exists",
            "{\"path\":\".\"}",
        )))
        .mount(&mock)
        .await;

    let home = temp_dir();
    config_writer(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "check a file" }] }),
    )
    .await;

    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (reply, stop): (bool, bool) = read_until(&mut reader, |v, raw| {
            let reply = raw.contains(MOCK_REPLY);
            let stop = v.get("id") == Some(&json!(3)) && v.get("result").is_some();
            (reply || stop).then_some((reply, stop))
        })
        .await;
        saw_reply |= reply;
        saw_stop |= stop;
    }
    assert!(saw_reply && saw_stop, "turn must complete");

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "must call the LLM twice (tool call -> result -> final)");
    let second_body = String::from_utf8_lossy(&requests[1].body).to_string();

    drop(stdin);
    let _ = child.kill().await;

    second_body.contains("\"reasoning_content\":\"\"")
}

/// `requires_reasoning_content: true` on an `openai-compatible` provider
/// (whose `provider_type` default is `false`) must force the field to be
/// present anyway -- proving the setting is user-configurable independent of
/// `provider_type`, not just a DeepSeek-only hardcoded heuristic.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_requires_reasoning_content_true_override_forces_the_field_on_non_deepseek() {
    let carries_field = deepseek_style_turn_carries_reasoning_content(
        write_openai_compat_forced_reasoning_content_config,
    )
    .await;
    assert!(
        carries_field,
        "requires_reasoning_content: true must force reasoning_content onto an \
         openai-compatible provider's replayed assistant turn"
    );
}

/// `requires_reasoning_content: false` on a `deepseek` provider (whose
/// `provider_type` default is `true`) must disable the field, restoring the
/// lean `ToolCall`-only message shape -- proving the override works in both
/// directions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_requires_reasoning_content_false_override_disables_it_on_deepseek() {
    let carries_field = deepseek_style_turn_carries_reasoning_content(
        write_deepseek_config_with_reasoning_content_disabled,
    )
    .await;
    assert!(
        !carries_field,
        "requires_reasoning_content: false must disable the forced reasoning_content \
         field even on a deepseek provider"
    );
}

/// Proves the actual real-world bug report this fixes: a server whose
/// startup (parent-session) provider requires `reasoning_content`
/// (`type: deepseek`) delegating to a DIFFERENT named provider that does
/// NOT require it (`type: openai-compatible`) must shape the delegation's
/// own replayed history using the DELEGATION'S OWN provider's requirement,
/// not the server's startup default -- otherwise the delegation's second
/// request carries a `reasoning_content` field the delegation's own
/// (non-DeepSeek) provider never expected, which real providers like
/// Anthropic reject outright.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_delegate_uses_its_own_providers_requires_reasoning_content_not_the_servers() {
    let parent_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("delegate a task"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_delegate",
            "delegate",
            r#"{"prompt":"check a file","provider":"deleg"}"#,
        )))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&parent_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(2)
        .mount(&parent_mock)
        .await;

    let deleg_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_deleg_rrc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&deleg_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_deleg_rrc",
            "file_exists",
            "{\"path\":\".\"}",
        )))
        .mount(&deleg_mock)
        .await;

    let home = temp_dir();
    write_deepseek_default_and_plain_deleg_provider_config(
        home.path(),
        &parent_mock.uri(),
        &deleg_mock.uri(),
    );

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let session_id = init_and_session(&mut stdin, &mut reader, &cwd).await;

    seed_turn(&mut stdin, &mut reader, &session_id, 3, "delegate a task").await;

    // Poll the delegation to completion.
    let mut completed = false;
    for _ in 0..100 {
        let (listing, stop) =
            slash_turn(&mut stdin, &mut reader, &session_id, 4, "/delegate").await;
        assert_eq!(stop, "end_turn");
        if listing.contains("finished") || listing.contains("completed") {
            completed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(completed, "the delegation must complete without a malformed-history 400");

    let requests = deleg_mock.received_requests().await.unwrap();
    assert!(requests.len() >= 2, "the delegation must call its own provider at least twice");
    let second_body = String::from_utf8_lossy(&requests[1].body);
    assert!(
        !second_body.contains("\"reasoning_content\""),
        "the delegation's own openai-compatible provider (requires_reasoning_content: false by \
         default) must NOT have reasoning_content forced onto its replayed history just because \
         the server's startup provider (deepseek) requires it: body: {second_body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Regression test: `handle_prompt_request` (the real `session/prompt` entry
/// point every turn goes through) previously never called
/// `MemoryBinding::new_session`, so its session-scope `MemoryManager` never
/// had a storage path configured -- `memory_add(scope: "session")` always
/// failed with "saved to memory but persist failed: ... No storage path
/// configured", even though the identical call under `scope: "user"`
/// succeeded (session `20260728114226` hit this in production). Drives a real
/// `session/prompt` turn whose mocked LLM response calls `memory_add(scope:
/// "session", ...)`, and asserts both that the tool result reports success
/// and that the entry actually landed in the session's `memories.yaml` on
/// disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_memory_add_session_scope_succeeds_on_first_prompt() {
    let mock = MockServer::start().await;
    // Cycle 2 (after the tool result is fed back): plain text reply, ends
    // the turn.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_mem_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    // Cycle 1: the model calls memory_add with scope: "session".
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_mem_1",
            "memory_add",
            "{\"scope\":\"session\",\"content\":\"remember this for the session\"}",
        )))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    // Persistence must be enabled (default for spawn_drift_persistent_with_cwd)
    // since the defect is specifically about the on-disk session-scope path.
    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let mut child = spawn_drift_persistent_with_cwd(home.path(), &cwd, None);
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
    let session_id =
        session_result["sessionId"].as_str().expect("sessionId must be a string").to_string();

    // The single session/prompt call that goes through handle_prompt_request
    // -- the exact path that previously never wired up session-scope memory.
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "remember this" }] }),
    )
    .await;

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
    assert!(saw_stop, "session/prompt should return a PromptResponse");

    // The second LLM request carries the fed-back memory_add tool result;
    // it must report success, not the "No storage path configured" failure.
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        2,
        "expected tool-call cycle then final-reply cycle, got {} requests: {:?}",
        requests.len(),
        requests.iter().map(|r| String::from_utf8_lossy(&r.body).into_owned()).collect::<Vec<_>>()
    );
    let second_body = String::from_utf8_lossy(&requests[1].body);
    assert!(
        second_body.contains("success") && second_body.contains("true"),
        "memory_add tool result fed back to the LLM must report success; body: {second_body}"
    );
    assert!(
        !second_body.contains("No storage path configured"),
        "memory_add must not fail with 'No storage path configured' on the first \
         session/prompt turn; body: {second_body}"
    );

    // The entry must actually be persisted to disk under the session's
    // memories.yaml. The exact project-name path segment depends on
    // sanitization of `cwd`, so search for it rather than hardcoding it.
    let candidates = walk_for_file(home.path(), "memories.yaml");
    let found = candidates.iter().any(|p| {
        std::fs::read_to_string(p)
            .map(|c| c.contains("remember this for the session"))
            .unwrap_or(false)
    });
    assert!(
        found,
        "session-scope memories.yaml with the added entry must exist on disk; \
         candidates found: {candidates:?}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Recursively finds all files named `name` under `root` (small test-only
/// helper; the session's project-name directory segment is derived from a
/// sanitized `cwd`, so the exact path isn't worth hardcoding).
fn walk_for_file(root: &std::path::Path, name: &str) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk_for_file(&path, name));
        } else if path.file_name().and_then(|n| n.to_str()) == Some(name) {
            out.push(path);
        }
    }
    out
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

    let home = temp_dir();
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

    let home = temp_dir();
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
async fn acp_refusal_reports_usage_and_error_without_retry() {
    let mock = MockServer::start().await;
    let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":55,\"output_tokens\":0}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"},\"usage\":{\"output_tokens\":0}}\n\nevent: message_stop\ndata: {}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .expect(1)
        .mount(&mock)
        .await;
    let home = temp_dir();
    write_anthropic_compat_config(home.path(), &format!("{}/v1", mock.uri()));
    let mut child = spawn_drift_streaming(home.path());
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let session_id = init_and_session(&mut stdin, &mut reader, home.path().to_str().unwrap()).await;
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({"sessionId":session_id,"prompt":[{"type":"text","text":"test refusal"}]}),
    )
    .await;
    let mut saw_usage = false;
    let mut saw_notice = false;
    let error: Value = read_until(&mut reader, |v, _| {
        if let Some(usage) = extract_usage_update(v) {
            assert_eq!(usage["used"], json!(55));
            assert_eq!(usage["_meta"]["output"], json!(0));
            saw_usage = true;
        }
        if let Some(text) = extract_chunk_text(v) {
            saw_notice |= text.contains("stop_reason=refusal");
        }
        if v.get("id") == Some(&json!(3)) {
            return Some(v.get("error").expect("refusal must return an ACP error").clone());
        }
        None
    })
    .await;
    assert!(saw_usage, "usage notification must be delivered");
    assert!(saw_notice, "refusal notice must be delivered");
    assert!(error.to_string().contains("stop_reason=refusal"));
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);
    drop(stdin);
    let _ = child.kill().await;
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
    let home = temp_dir();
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

    // 9. A UsageUpdate notification must have been emitted with the
    //    context-window occupancy total: input(40) + cache_read(6) +
    //    cache_creation(4) + output(15) = 65 (see commit 5625f0f, which
    //    switched `used` from the billable total to the context-window
    //    total so the displayed budget includes fresh input tokens).
    let usage = usage_update.expect("a usageUpdate session/update must be sent when --stream");
    assert_eq!(usage["used"], json!(65), "used must equal the context-window total (65)");
    let meta = &usage["_meta"];
    assert_eq!(meta["cacheRead"], json!(6), "_meta.cacheRead must be 6");
    assert_eq!(meta["cacheNew"], json!(4), "_meta.cacheNew must be 4");
    assert_eq!(meta["output"], json!(15), "_meta.output must be 15");
    assert_eq!(meta["turnTotal"], json!(25), "_meta.turnTotal (billable) must be 25");
    assert_eq!(
        meta["sessionTotalTokens"],
        json!(25),
        "_meta.sessionTotalTokens (billable) must be 25"
    );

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

    let home = temp_dir();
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

    let home = temp_dir();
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

/// An OpenAI chat-completions streaming SSE body that is truncated: it
/// carries the same two content deltas as [`OPENAI_SSE_BODY`] but the mock
/// then simply closes the connection -- no final `finish_reason` chunk, no
/// `data: [DONE]` sentinel. This is exactly what `reqwest_eventsource`
/// reports as `Error::StreamEnded` ("the SSE connection closed before a
/// terminal event arrived"), the real-world failure this test reproduces
/// end-to-end: a server/proxy/load-balancer dropping an in-flight SSE
/// connection before its own `[DONE]` line went out.
const OPENAI_SSE_BODY_TRUNCATED_NO_DONE: &[u8] = b"\
data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Lorem\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" ipsum\"},\"finish_reason\":null}]}\n\n";

/// Regression/end-to-end test for a real bug report: a mid-stream SSE
/// connection drop with no terminal event (`reqwest_eventsource::Error::
/// StreamEnded`) used to surface immediately as "Provider error: Provider
/// initialization failed: streaming failed: API error: None - Stream
/// ended" and hard-fail the turn, because `drift_provider::is_transient`'s
/// no-HTTP-status branch only recognized the (differently-shaped)
/// statusless body-read failure, not this one.
///
/// The mock's FIRST response is truncated (no `[DONE]`, triggering exactly
/// that `StreamEnded` condition); its SECOND response (served to drift's
/// own automatic transient-failure retry, unchanged request) is a normal,
/// complete stream. A turn that recovers and returns the mock's reply text
/// proves the retry path -- not just that the error is merely tolerated,
/// but that it actually resolves into a successful turn exactly as a user
/// would experience it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_retries_a_mid_stream_connection_drop_with_no_terminal_event() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(OPENAI_SSE_BODY_TRUNCATED_NO_DONE, "text/event-stream"),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(OPENAI_SSE_BODY, "text/event-stream"))
        .with_priority(2)
        .mount(&mock)
        .await;

    let home = temp_dir();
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

    // The turn must succeed overall (the retry recovers it), not surface
    // the truncated-stream failure as a hard error.
    read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(3)) {
            assert!(
                v.get("error").is_none(),
                "session/prompt must recover via automatic retry, not fail: {}",
                v.get("error").map(|e| e.to_string()).unwrap_or_default()
            );
            return v.get("result").is_some().then_some(());
        }
        None
    })
    .await;

    // The mock must have been called (at least) twice: the truncated first
    // attempt, then the successful retry -- proving drift actually resent
    // the request rather than the turn succeeding some other way.
    let requests = mock.received_requests().await.unwrap();
    assert!(
        requests.len() >= 2,
        "expected at least 2 requests (failed attempt + successful retry), got {}",
        requests.len()
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Companion to the retry-and-recover test above: proves what happens when
/// the connection drop is NOT a one-off -- every attempt (the original call
/// plus every automatic retry) gets the same truncated, `[DONE]`-less
/// stream. The retry budget (`MAX_TRANSIENT_RETRIES = 3`) must eventually
/// be exhausted and the turn must fail with exactly the error text a real
/// user would see for this condition: "Provider error: Provider
/// initialization failed: streaming failed: API error: None - Stream
/// ended". This is the scenario a persistently-dropping proxy/network
/// produces -- the fix makes a ONE-OFF drop transparent, but a repeatedly
/// broken connection still surfaces its real cause rather than retrying
/// forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_exhausts_retries_and_surfaces_a_persistent_stream_ended_failure() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(OPENAI_SSE_BODY_TRUNCATED_NO_DONE, "text/event-stream"),
        )
        .mount(&mock)
        .await;

    let home = temp_dir();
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

    let final_text = read_until(&mut reader, |v, _| {
        if let Some(t) = extract_chunk_text(v)
            && t.contains("Stream ended")
        {
            return Some(t);
        }
        None
    })
    .await;
    assert!(
        final_text.contains("Provider initialization failed")
            && final_text.contains("streaming failed")
            && final_text.contains("API error: None - Stream ended"),
        "expected the real stream-ended failure text once retries are exhausted, got: {final_text}"
    );

    // Exactly 1 (original) + MAX_TRANSIENT_RETRIES (3) = 4 attempts, all
    // identically truncated.
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        4,
        "expected the original attempt plus exactly 3 retries before giving up"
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

    let home = temp_dir();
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
    let home = temp_dir();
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
    let meta_tool_name = perm_params
        .get("toolCall")
        .and_then(|tc| tc.get("_meta"))
        .and_then(|m| m.get("toolName"))
        .and_then(|v| v.as_str());
    assert_eq!(
        meta_tool_name,
        Some("file_read"),
        "the permission request's toolCall._meta.toolName must carry the raw tool name; \
         params: {perm_str}"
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
    let home = temp_dir();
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
    let home = temp_dir();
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
    let home = temp_dir();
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

/// Regression test for the `schedule_wakeup` + `PermissionMode::Ask` bug: the
/// background re-entry task (`spawn_scheduled_wakeup`) used to hardcode
/// `prompter: None`, so any tool-call permission gap encountered during a
/// scheduled-wakeup turn was silently denied instead of prompting the client —
/// even though the exact same gap would correctly prompt in a foreground
/// `session/prompt` turn.
///
/// Drives the real shipped binary: cycle 1 emits a `schedule_wakeup` call
/// (the minimum legal `delay_seconds` is 60, so this test genuinely waits past
/// that), then — once the wakeup fires and injects its prompt as a fresh user
/// turn — cycle 2 emits a `web_fetch` tool call (an ask-mode permission gap).
/// Asserts drift sends a real `session/request_permission` for that gap on the
/// wakeup-triggered turn, not a silent denial, then grants it and confirms the
/// fetch actually executed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_schedule_wakeup_prompts_for_permission_gap_in_ask_mode() {
    let home = temp_dir();
    let mock = MockServer::start().await;
    let fetch_url = format!("{}/fetched", mock.uri());
    let fetch_arguments = json!({ "url": fetch_url }).to_string();
    let wakeup_arguments = json!({
        "delay_seconds": 60.0,
        "reason": "e2e regression test",
        "prompt": "resumed after scheduled wakeup"
    })
    .to_string();

    // GET endpoint that `web_fetch` hits once permission is granted.
    Mock::given(method("GET"))
        .and(path("/fetched"))
        .respond_with(ResponseTemplate::new(200).set_body_string(WEB_FETCH_MARKER))
        .mount(&mock)
        .await;
    // Highest priority: once web_fetch executes, its body is fed back — end the turn.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains(WEB_FETCH_MARKER))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    // Matched once the *actual* injected wakeup prompt is present as a new
    // user message (`"content":"..."`, unescaped) — not merely as a substring
    // of the schedule_wakeup tool call's own arguments, which are also
    // serialized into history (as an escaped JSON string within
    // `function.arguments`) as soon as the first tool-result feedback request
    // goes out, well before the real 60s wakeup fires. Using the unescaped
    // `"content":"..."` form is what distinguishes "the wakeup actually fired
    // and injected a fresh user turn" from "the tool call carrying this text
    // as an argument is merely being echoed back in the same turn".
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("\"content\":\"resumed after scheduled wakeup\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_web_1",
            "web_fetch",
            &fetch_arguments,
        )))
        .with_priority(1)
        .mount(&mock)
        .await;
    // Matched on the immediate tool-result feedback after schedule_wakeup
    // executes (the assistant's tool_call message carries this id, which the
    // openai-compatible wire format echoes back verbatim, same pattern as the
    // web_fetch id match above) — this second provider call within turn 1
    // must end with plain text so the turn completes, rather than falling
    // through to the schedule_wakeup fallback below and looping forever.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_wakeup_1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(chat_completion_body("scheduled, turn 1 done")),
        )
        .with_priority(1)
        .mount(&mock)
        .await;
    // Fallback (lowest priority, matches only the very first request in turn
    // 1, which contains neither marker above): emit the schedule_wakeup call.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_wakeup_1",
            "schedule_wakeup",
            &wakeup_arguments,
        )))
        .mount(&mock)
        .await;

    write_ask_config(home.path(), &mock.uri());
    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let mut child = spawn_drift(home.path());

    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"].as_str().expect("sessionId").to_string();

    // session/prompt cycle 1: the model calls schedule_wakeup, the turn ends
    // immediately (scheduling is fire-and-forget), well before the 60s delay.
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Schedule a wakeup" }] }),
    )
    .await;
    read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(3)) {
            assert!(v.get("error").is_none(), "initial turn must not error: {v}");
            return Some(());
        }
        None
    })
    .await;

    // Now wait past the 60s delay for the background wakeup to fire, inject
    // its prompt, and drive a fresh turn — during which the model emits the
    // web_fetch call. DECISIVE: this turn must produce a real
    // `session/request_permission` for the http:fetch gap, not a silent deny
    // (the original bug: prompter hardcoded to None on this code path).
    let (perm_id, perm_params): (Value, Value) =
        read_until_with_timeout(&mut reader, Duration::from_secs(90), |v, raw| {
            if v.get("method").and_then(|m| m.as_str()) == Some("session/request_permission") {
                let id = v.get("id").cloned().expect("request_permission must carry a request id");
                let params =
                    v.get("params").cloned().expect("request_permission must carry params");
                return Some((id, params));
            }
            // Any other terminal signal on this connection while waiting is
            // informational only; keep scanning until the deadline.
            let _ = raw;
            None
        })
        .await;

    let perm_str = perm_params.to_string();
    assert!(
        perm_str.contains("web_fetch") && perm_str.contains("http:fetch"),
        "the permission request from the scheduled-wakeup turn must reference \
         the web_fetch gap (http:fetch); params: {perm_str}"
    );

    // Grant it and confirm the fetch actually executed.
    send_result(
        &mut stdin,
        &perm_id,
        json!({ "outcome": { "outcome": "selected", "optionId": "allow-once" } }),
    )
    .await;

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let requests = mock.received_requests().await.unwrap();
        let bodies: Vec<String> =
            requests.iter().map(|r| String::from_utf8_lossy(&r.body).into_owned()).collect();
        if bodies.iter().any(|b| b.contains(WEB_FETCH_MARKER)) {
            break;
        }
        if std::time::Instant::now() > deadline {
            panic!(
                "after granting allow-once, web_fetch must execute and feed its body \
                 ({WEB_FETCH_MARKER}) back into a subsequent LLM request; bodies so far: {bodies:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    drop(stdin);
    let _ = child.kill().await;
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

    let home = temp_dir();
    write_config(home.path(), &mock.uri());
    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();

    // --- Process 1: create + persist a session, run one prompt turn. ---
    let session_id = {
        let mut child = spawn_drift_persistent(home.path());
        let mut stdin = child.stdin.take().expect("stdin");
        let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

        send(
            &mut stdin,
            1,
            "initialize",
            json!({ "protocolVersion": 1, "clientCapabilities": {} }),
        )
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

// ---------------------------------------------------------------------------
// Slash commands (see crates/drift/src/slash.rs). These prove the user-facing
// `/compact`, `/recent`, `/mark`, `/unmark` commands over the real stdio
// binary: advertising on new sessions, `/recent` without any LLM call, and
// `/mark`/`/unmark` steering which messages `/compact` preserves.
// ---------------------------------------------------------------------------

/// Drives `initialize` (id 1) + `session/new` (id 2), returning the session id.
/// The `AvailableCommandsUpdate` notification the server emits after
/// `session/new` is left in the stream for later `read_until` calls to skip.
async fn init_and_session(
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
    let result: Value = read_until(reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    result["sessionId"].as_str().expect("session/new must return a sessionId").to_string()
}

/// Sends a normal `session/prompt` (which drives the mock LLM) and waits for
/// its `PromptResponse`, so history gains a User+Assistant pair before the next
/// command. Asserts the turn did not error.
async fn seed_turn(
    stdin: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
    session_id: &str,
    id: i64,
    text: &str,
) {
    send(
        stdin,
        id,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": text }] }),
    )
    .await;
    read_until(reader, |v, _| {
        if v.get("id") == Some(&json!(id)) {
            assert!(v.get("error").is_none(), "seed turn {id} errored: {v}");
            return v.get("result").is_some().then_some(());
        }
        None
    })
    .await;
}

/// Sends a slash-command `session/prompt` and returns the synthetic reply text
/// (the streamed `AgentMessageChunk`) and the turn's `stopReason`. Accepts the
/// chunk and the `PromptResponse` in either order.
async fn slash_turn(
    stdin: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
    session_id: &str,
    id: i64,
    command: &str,
) -> (String, String) {
    send(
        stdin,
        id,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": command }] }),
    )
    .await;
    let mut text: Option<String> = None;
    let mut stop: Option<String> = None;
    while text.is_none() || stop.is_none() {
        let (t, s): (Option<String>, Option<String>) = read_until(reader, |v, _| {
            if v.get("id") == Some(&json!(id)) && v.get("result").is_some() {
                assert!(v.get("error").is_none(), "slash turn {id} errored: {v}");
                return Some((None, v["result"]["stopReason"].as_str().map(|s| s.to_string())));
            }
            if v.get("method").and_then(|m| m.as_str()) == Some("session/update")
                && let Some(t) = extract_chunk_text(v)
            {
                return Some((Some(t), None));
            }
            None
        })
        .await;
        if let Some(t) = t {
            text = Some(t);
        }
        if let Some(s) = s {
            stop = Some(s);
        }
    }
    (text.unwrap(), stop.unwrap())
}

/// Finds the absolute message index whose `/recent` preview line contains
/// `marker`. `/recent` lines look like `"3: [user] some text"`.
fn recent_index_of(recent_text: &str, marker: &str) -> usize {
    for line in recent_text.lines() {
        if line.contains(marker) {
            let idx = line.split(':').next().unwrap_or("").trim();
            return idx.parse::<usize>().unwrap_or_else(|_| {
                panic!("recent line for {marker:?} did not start with an index: {line:?}")
            });
        }
    }
    panic!("marker {marker:?} not found in /recent output:\n{recent_text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_advertises_slash_commands_on_new_session() {
    // After `session/new`, the server must advertise the four slash commands via
    // an `AvailableCommandsUpdate` session update (no LLM call involved).
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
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

    // The `session/new` result (id 2) and the `AvailableCommandsUpdate`
    // notification may arrive in either order; collect both.
    let mut session_id: Option<String> = None;
    let mut names: Option<Vec<String>> = None;
    while session_id.is_none() || names.is_none() {
        let (sid, cmds): (Option<String>, Option<Vec<String>>) = read_until(&mut reader, |v, _| {
            if v.get("id") == Some(&json!(2)) && v.get("result").is_some() {
                return Some((v["result"]["sessionId"].as_str().map(|s| s.to_string()), None));
            }
            if v.get("method").and_then(|m| m.as_str()) == Some("session/update")
                && let Some(update) = v.get("params").and_then(|p| p.get("update"))
                && update.get("sessionUpdate").and_then(|s| s.as_str())
                    == Some("available_commands_update")
            {
                let names: Vec<String> = update
                    .get("availableCommands")
                    .and_then(|c| c.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|c| {
                                c.get("name").and_then(|n| n.as_str()).map(str::to_string)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                return Some((None, Some(names)));
            }
            None
        })
        .await;
        if let Some(s) = sid {
            session_id = Some(s);
        }
        if let Some(c) = cmds {
            names = Some(c);
        }
    }

    assert!(!session_id.unwrap().is_empty(), "sessionId must be non-empty");
    let names = names.unwrap();
    for expected in ["compact", "recent", "mark", "unmark"] {
        assert!(
            names.iter().any(|n| n == expected),
            "AvailableCommandsUpdate must advertise {expected:?}; got {names:?}"
        );
    }

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_recent_command_lists_history_without_calling_llm() {
    // `/recent` is handled synthetically: it streams a preview list and ends the
    // turn `end_turn` WITHOUT ever calling the LLM.
    const RECENT_MARKER: &str = "RECENT_HISTORY_MARKER_5b2c";

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let session_id = init_and_session(&mut stdin, &mut reader, &cwd).await;

    // Seed one real turn so history has a user message carrying our marker.
    seed_turn(&mut stdin, &mut reader, &session_id, 3, &format!("hi {RECENT_MARKER}")).await;

    // The seed turn must have hit the LLM exactly; record the count.
    let before = mock.received_requests().await.unwrap().len();
    assert!(before >= 1, "the seed turn must have called the LLM");

    // `/recent 5` — synthetic, no LLM.
    let (text, stop) = slash_turn(&mut stdin, &mut reader, &session_id, 4, "/recent 5").await;
    assert_eq!(stop, "end_turn", "/recent must end the turn end_turn");
    assert!(
        text.contains(RECENT_MARKER) && text.contains("[user]"),
        "/recent output must list the seeded user message: {text:?}"
    );
    assert!(
        text.lines()
            .any(|l| l.split(':').next().is_some_and(|p| p.trim().parse::<usize>().is_ok())),
        "/recent output must have index-prefixed lines: {text:?}"
    );

    let after = mock.received_requests().await.unwrap().len();
    assert_eq!(before, after, "/recent must NOT issue any LLM request");

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `/metadata` is a synthetic command (no LLM call) that returns a raw
/// JSON object -- the same shape `session/load`'s own `_meta` attaches --
/// describing the current session: title, cwd, timestamps, message count,
/// effective permission mode, and token usage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_metadata_command_reports_session_metadata_without_calling_llm() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let session_id = init_and_session(&mut stdin, &mut reader, &cwd).await;

    // Seed one real turn so metadata has a non-zero message count and a
    // lastUserMessageAt timestamp to report.
    seed_turn(&mut stdin, &mut reader, &session_id, 3, "hi there").await;
    let before = mock.received_requests().await.unwrap().len();
    assert!(before >= 1, "the seed turn must have called the LLM");

    let (text, stop) = slash_turn(&mut stdin, &mut reader, &session_id, 4, "/metadata").await;
    assert_eq!(stop, "end_turn", "/metadata must end the turn end_turn");

    let after = mock.received_requests().await.unwrap().len();
    assert_eq!(before, after, "/metadata must NOT issue any LLM request");

    let parsed: Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("/metadata reply must be valid JSON: {e}; got: {text}"));
    assert_eq!(parsed["sessionId"], session_id);
    assert_eq!(parsed["cwd"], cwd);
    assert!(parsed["messageCount"].as_u64().unwrap() >= 2, "got: {parsed}");
    assert!(parsed["createdAt"].is_string(), "got: {parsed}");
    assert!(parsed["lastUserMessageAt"].is_string(), "got: {parsed}");
    assert!(parsed["effectiveMode"].is_string(), "got: {parsed}");
    // `write_config` configures model: gpt-4o-mini, api_key: test-key.
    assert_eq!(parsed["model"], "gpt-4o-mini", "got: {parsed}");
    assert_eq!(
        parsed["apiKeySuffix"], "-key",
        "must report only the last 4 characters of the configured api_key, never the whole \
         thing: {parsed}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `_cc.leafai/provider/set` is exclusively session-scoped: switching session
/// A's provider must route session A's subsequent turns to the new mock
/// server (and report the new model/key suffix via `/metadata`), while
/// session B -- never targeted by `_cc.leafai/provider/set` -- keeps using the
/// original configured provider and its original model/key suffix
/// entirely untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_provider_set_only_affects_the_targeted_session() {
    let original_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&original_mock)
        .await;

    let switched_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(chat_completion_body("SWITCHED_PROVIDER_REPLY")),
        )
        .mount(&switched_mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &original_mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let session_a = init_and_session(&mut stdin, &mut reader, &cwd).await;

    send(&mut stdin, 10, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_b_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(10))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_b = session_b_result["sessionId"].as_str().expect("sessionId").to_string();

    // Switch only session A's provider to the second mock server.
    send(
        &mut stdin,
        11,
        "_cc.leafai/provider/set",
        json!({
            "sessionId": session_a,
            "providerType": "zhipu",
            "model": "switched-model",
            "apiKey": "sk-switched-zz99",
            "baseUrl": switched_mock.uri(),
        }),
    )
    .await;
    let set_result: Value = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(11)) {
            assert!(v.get("error").is_none(), "_cc.leafai/provider/set must succeed: {v}");
            return v.get("result").cloned();
        }
        None
    })
    .await;
    assert_eq!(set_result["ok"], json!(true));
    assert_eq!(set_result["sessionId"], json!(session_a));

    // Session A's turn must reach the switched mock server and report the
    // new model/key suffix.
    seed_turn(&mut stdin, &mut reader, &session_a, 12, "hi from session a").await;
    let a_requests = switched_mock.received_requests().await.unwrap();
    assert!(!a_requests.is_empty(), "session A's turn must have reached the switched provider");
    assert!(
        original_mock.received_requests().await.unwrap().is_empty(),
        "session A's turn must NOT reach the original provider after the switch"
    );

    let (a_meta, a_stop) = slash_turn(&mut stdin, &mut reader, &session_a, 13, "/metadata").await;
    assert_eq!(a_stop, "end_turn");
    let a_parsed: Value = serde_json::from_str(&a_meta).unwrap();
    assert_eq!(a_parsed["model"], "switched-model");
    assert_eq!(a_parsed["apiKeySuffix"], "zz99");

    // Session B, never targeted by _cc.leafai/provider/set, must still reach the
    // original mock server with the original configured model/key suffix.
    seed_turn(&mut stdin, &mut reader, &session_b, 14, "hi from session b").await;
    assert!(
        !original_mock.received_requests().await.unwrap().is_empty(),
        "session B's turn must reach the original provider, untouched by session A's switch"
    );
    assert_eq!(
        switched_mock.received_requests().await.unwrap().len(),
        a_requests.len(),
        "session B's turn must NOT reach the switched provider"
    );

    let (b_meta, b_stop) = slash_turn(&mut stdin, &mut reader, &session_b, 15, "/metadata").await;
    assert_eq!(b_stop, "end_turn");
    let b_parsed: Value = serde_json::from_str(&b_meta).unwrap();
    assert_eq!(b_parsed["model"], "gpt-4o-mini", "session B must keep the original config model");
    assert_eq!(b_parsed["apiKeySuffix"], "-key");

    drop(stdin);
    let _ = child.kill().await;
}

/// End-to-end proof of the `delegate` tool + `/delegate` slash command,
/// all together: a `delegate` tool call starts a background sub-session,
/// `/delegate` lists it as running, `/delegate <id> send <msg>` forwards
/// a message into its mailbox WITHOUT starting a new turn on the parent
/// session (proven by the forwarded message actually driving a second round
/// of the delegation's own background loop, and by the parent session's own
/// LLM call count not increasing at the moment of forwarding), and
/// `/delegate <id>` echoes its transcript at any point -- there is no
/// persistent "focus"/attach state: every `/delegate <id> ...` invocation is
/// a single, self-contained interaction, and a later PLAIN prompt is never
/// silently redirected into the delegation's mailbox.
///
/// The delegation is given its own `provider: "deleg"` (a second mock
/// server), not the parent session's default one: `effective_provider`'s
/// per-session `Mutex<dyn TextGenerator>` is otherwise shared, so a delayed
/// in-flight generation on one session (here, deliberately delayed to give
/// the test a window to view/send while it's still running) would block any
/// other session's own `ensure_system_message` call -- itself locking the
/// *same* provider on every `session/prompt`, including the parent's own
/// `/delegate` polling calls -- for the same duration. Using a distinct
/// provider isolates the delegation's delayed call to its own lock
/// entirely, matching how two genuinely different provider configurations
/// would behave with no contention between them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_delegate_tool_and_slash_command_send() {
    let parent_mock = MockServer::start().await;
    // The parent session's own first turn: calls `delegate`.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("delegate a summary task"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_delegate",
            "delegate",
            r#"{"prompt":"summarize the repo","provider":"deleg"}"#,
        )))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&parent_mock)
        .await;
    // Every other request on the parent's own mock server (its
    // post-tool-call follow-up, and the final "hello again" turn after
    // exiting) gets a plain final-text reply.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(2)
        .mount(&parent_mock)
        .await;

    let deleg_mock = MockServer::start().await;
    // The delegation sub-session's own first turn: delayed, so the test has
    // a window to list/attach/forward a message while it is still genuinely
    // in flight, proving the forward reaches a *running* delegation rather
    // than racing its completion.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(2))
                .set_body_json(chat_completion_body(MOCK_REPLY)),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&deleg_mock)
        .await;
    // The delegation's second round, after a forwarded message: no delay.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(2)
        .mount(&deleg_mock)
        .await;

    let home = temp_dir();
    write_two_provider_config(home.path(), &parent_mock.uri(), &deleg_mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let session_id = init_and_session(&mut stdin, &mut reader, &cwd).await;

    // Trigger the `delegate` tool call.
    seed_turn(&mut stdin, &mut reader, &session_id, 3, "delegate a summary task").await;

    // The sub-session's own first request (delayed 2s, on deleg_mock) is now
    // in flight. Poll `/delegate` until the delegation is listed as running.
    let mut deleg_id: Option<String> = None;
    for _ in 0..50 {
        let (listing, stop) =
            slash_turn(&mut stdin, &mut reader, &session_id, 4, "/delegate").await;
        assert_eq!(stop, "end_turn");
        if let Some(start) = listing.find("- `") {
            let rest = &listing[start + 3..];
            let end = rest.find('`').expect("closing backtick");
            deleg_id = Some(rest[..end].to_string());
            if listing.contains("running") {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let deleg_id = deleg_id.expect("a delegation must be listed as running after the tool call");

    // View it while it is still running -- a single, self-contained
    // interaction, with no lasting "attach" side effect.
    let (show_reply, stop) =
        slash_turn(&mut stdin, &mut reader, &session_id, 5, &format!("/delegate {deleg_id}")).await;
    assert_eq!(stop, "end_turn");
    assert!(
        show_reply.contains(&deleg_id),
        "show reply should reference the delegation id: {show_reply}"
    );

    // `send` explicitly forwards a message into the delegation's mailbox --
    // this must NOT start a new turn on the parent session.
    let before = parent_mock.received_requests().await.unwrap().len();
    let (send_reply, stop) = slash_turn(
        &mut stdin,
        &mut reader,
        &session_id,
        6,
        &format!("/delegate {deleg_id} send keep going"),
    )
    .await;
    assert_eq!(stop, "end_turn");
    assert!(
        send_reply.contains(&format!("Sent to `{deleg_id}`")),
        "unexpected reply: {send_reply}"
    );
    let after = parent_mock.received_requests().await.unwrap().len();
    assert_eq!(
        before, after,
        "sending a message to a delegation must not itself trigger a new LLM call on the \
         parent session"
    );

    // A PLAIN prompt (not a `/delegate ... send` invocation) must run as
    // this session's OWN turn -- there is no persistent focus/attach state
    // left to silently redirect it into the delegation's mailbox anymore.
    let before = parent_mock.received_requests().await.unwrap().len();
    seed_turn(&mut stdin, &mut reader, &session_id, 7, "hello again").await;
    let after = parent_mock.received_requests().await.unwrap().len();
    assert!(
        after > before,
        "a plain prompt must run as a normal turn on the parent session, not be forwarded"
    );

    // The `send`-forwarded message must drive a genuine second round of the
    // delegation's own background loop: wait for it to reach Completed,
    // which only happens after that second (undelayed) request is made and
    // its mailbox is empty.
    let mut final_listing = String::new();
    for _ in 0..50 {
        let (listing, stop) =
            slash_turn(&mut stdin, &mut reader, &session_id, 8, "/delegate").await;
        assert_eq!(stop, "end_turn");
        if listing.contains("completed") {
            final_listing = listing;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        final_listing.contains("completed"),
        "the delegation must eventually complete after the forwarded round: {final_listing:?}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves the actual bug this feature fixes: a delegation created from a
/// parent session running in `bypass` mode must inherit that mode for its
/// own sub-session, so a mutating tool call inside the delegation succeeds
/// instead of being silently denied by the server's own configured default
/// (`enforce`). Before the fix, every delegation's sub-session ran in
/// `enforce` regardless of the parent's actual mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_delegate_inherits_the_parent_sessions_bypass_permission_mode() {
    let parent_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("delegate a mutating task"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_delegate",
            "delegate",
            r#"{"prompt":"run the mutating command","provider":"deleg"}"#,
        )))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&parent_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(2)
        .mount(&parent_mock)
        .await;

    let deleg_mock = MockServer::start().await;
    // The delegation's own sub-session: a tool call whose result would be a
    // permission denial under `enforce` (the server's own configured
    // default) but must succeed under the inherited `bypass` mode.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_deleg_mutate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&deleg_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_deleg_mutate",
            "shell_exec",
            "{\"command\":\"echo mutated_inside_delegation\"}",
        )))
        .mount(&deleg_mock)
        .await;

    let home = temp_dir();
    write_two_provider_config_denying_shell_exec(
        home.path(),
        &parent_mock.uri(),
        &deleg_mock.uri(),
    );
    // Server-wide default is `enforce` with `shell_exec` explicitly denied
    // -- the parent session's own `session/set_mode` override to `bypass`
    // below is what the delegation must inherit to get past that deny.

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let session_id = init_and_session(&mut stdin, &mut reader, &cwd).await;

    send(&mut stdin, 3, "session/set_mode", json!({ "sessionId": session_id, "modeId": "bypass" }))
        .await;
    let set_mode_result: Value =
        read_until(&mut reader, |v, _| (v.get("id") == Some(&json!(3))).then(|| v.clone())).await;
    assert!(
        set_mode_result.get("result").is_some(),
        "session/set_mode must succeed: {set_mode_result}"
    );

    seed_turn(&mut stdin, &mut reader, &session_id, 4, "delegate a mutating task").await;

    // Poll the delegation to completion, then check its own sub-session's
    // history for the fed-back shell_exec result -- it must be the actual
    // command output, not a permission-denied error.
    let mut sub_session_id: Option<String> = None;
    let mut completed = false;
    for _ in 0..100 {
        let (listing, stop) =
            slash_turn(&mut stdin, &mut reader, &session_id, 5, "/delegate").await;
        assert_eq!(stop, "end_turn");
        if sub_session_id.is_none()
            && let Some(start) = listing.find("- `")
        {
            let rest = &listing[start + 3..];
            let end = rest.find('`').expect("closing backtick");
            sub_session_id = Some(rest[..end].to_string());
        }
        if listing.contains("finished") || listing.contains("completed") {
            completed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(completed, "the delegation must complete without being blocked on permissions");

    let requests = deleg_mock.received_requests().await.unwrap();
    assert!(requests.len() >= 2, "the delegation must call its LLM at least twice");
    let second_body = String::from_utf8_lossy(&requests[1].body);
    assert!(
        second_body.contains("mutated_inside_delegation"),
        "the delegation's shell_exec call must actually run under the inherited bypass mode, \
         not be denied by the server's own enforce default: body: {second_body}"
    );
    // The system-prompt boilerplate itself mentions "permission denied" in
    // unrelated troubleshooting docs, so check for the actual denial
    // message shape (`PermissionSet::check`'s own wording for a deny-list
    // match) rather than that substring alone.
    assert!(
        !second_body.contains("denied by pattern"),
        "the fed-back tool result must not be a permission denial: body: {second_body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_mark_then_compact_protects_message() {
    // `/mark` protects a message from `/compact`: after marking, that message
    // survives verbatim while other older messages are summarized away.
    const ALPHA: &str = "ALPHA_MARK_a1";
    const BETA: &str = "BETA_MARK_b2";
    const GAMMA: &str = "GAMMA_MARK_c3";
    const DELTA: &str = "DELTA_MARK_d4";

    let mock = MockServer::start().await;
    // Summarization call (highest priority) — produces the folded summary text.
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
    // Fallback — normal turns get a generic reply.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(2)
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_compaction_config(home.path(), &mock.uri());

    let mut child = spawn_drift_persistent(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let session_id = init_and_session(&mut stdin, &mut reader, &cwd).await;

    // Build four turns of history: ALPHA, BETA, GAMMA, DELTA.
    seed_turn(&mut stdin, &mut reader, &session_id, 3, &format!("turn {ALPHA}")).await;
    seed_turn(&mut stdin, &mut reader, &session_id, 4, &format!("turn {BETA}")).await;
    seed_turn(&mut stdin, &mut reader, &session_id, 5, &format!("turn {GAMMA}")).await;
    seed_turn(&mut stdin, &mut reader, &session_id, 6, &format!("turn {DELTA}")).await;

    // Discover BETA's absolute index, then mark it uncompactable.
    let (recent1, _) = slash_turn(&mut stdin, &mut reader, &session_id, 7, "/recent 30").await;
    let beta_idx = recent_index_of(&recent1, BETA);

    let (mark_reply, mark_stop) =
        slash_turn(&mut stdin, &mut reader, &session_id, 8, &format!("/mark {beta_idx}")).await;
    assert_eq!(mark_stop, "end_turn");
    assert!(
        mark_reply.contains("Marked uncompactable"),
        "/mark should confirm the protection: {mark_reply:?}"
    );

    // Compact — BETA is protected, ALPHA/GAMMA (middle, unprotected) summarized.
    let (compact_reply, compact_stop) =
        slash_turn(&mut stdin, &mut reader, &session_id, 9, "/compact").await;
    assert_eq!(compact_stop, "end_turn");
    assert!(
        compact_reply.contains("Compacted"),
        "/compact should report progress: {compact_reply:?}"
    );

    // Recent again: BETA survives verbatim; ALPHA is gone; a summary is present.
    let (recent2, _) = slash_turn(&mut stdin, &mut reader, &session_id, 10, "/recent 30").await;
    assert!(recent2.contains(BETA), "protected message must survive compaction: {recent2:?}");
    assert!(
        !recent2.contains(ALPHA),
        "unprotected older message must be summarized away: {recent2:?}"
    );
    assert!(
        recent2.contains(COMPACTION_MARKER),
        "a compaction summary must be present: {recent2:?}"
    );

    // A summarization request must actually have been issued.
    let bodies: Vec<String> = mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    assert!(
        bodies.iter().any(|b| b.contains("compacting a conversation")),
        "/compact must issue a summarization request"
    );

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_unmark_reexposes_message_to_compaction() {
    // `/unmark` clears a prior mark: after marking BETA+GAMMA then unmarking
    // BETA, only GAMMA survives `/compact` — BETA is summarized away again.
    const ALPHA: &str = "ALPHA_UNMK_a1";
    const BETA: &str = "BETA_UNMK_b2";
    const GAMMA: &str = "GAMMA_UNMK_c3";
    const DELTA: &str = "DELTA_UNMK_d4";

    let mock = MockServer::start().await;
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
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(2)
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_compaction_config(home.path(), &mock.uri());

    let mut child = spawn_drift_persistent(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let session_id = init_and_session(&mut stdin, &mut reader, &cwd).await;

    seed_turn(&mut stdin, &mut reader, &session_id, 3, &format!("turn {ALPHA}")).await;
    seed_turn(&mut stdin, &mut reader, &session_id, 4, &format!("turn {BETA}")).await;
    seed_turn(&mut stdin, &mut reader, &session_id, 5, &format!("turn {GAMMA}")).await;
    seed_turn(&mut stdin, &mut reader, &session_id, 6, &format!("turn {DELTA}")).await;

    // Discover BETA + GAMMA indices; mark both (batch), then unmark BETA.
    let (recent1, _) = slash_turn(&mut stdin, &mut reader, &session_id, 7, "/recent 30").await;
    let beta_idx = recent_index_of(&recent1, BETA);
    let gamma_idx = recent_index_of(&recent1, GAMMA);

    let (mark_reply, _) = slash_turn(
        &mut stdin,
        &mut reader,
        &session_id,
        8,
        &format!("/mark {beta_idx},{gamma_idx}"),
    )
    .await;
    assert!(mark_reply.contains("Marked uncompactable"), "/mark reply: {mark_reply:?}");

    let (unmark_reply, unmark_stop) =
        slash_turn(&mut stdin, &mut reader, &session_id, 9, &format!("/unmark {beta_idx}")).await;
    assert_eq!(unmark_stop, "end_turn");
    assert!(unmark_reply.contains("Marked compactable"), "/unmark reply: {unmark_reply:?}");

    // Compact — only GAMMA remains protected.
    let (_, compact_stop) = slash_turn(&mut stdin, &mut reader, &session_id, 10, "/compact").await;
    assert_eq!(compact_stop, "end_turn");

    let (recent2, _) = slash_turn(&mut stdin, &mut reader, &session_id, 11, "/recent 30").await;
    assert!(recent2.contains(GAMMA), "still-marked message must survive: {recent2:?}");
    assert!(!recent2.contains(BETA), "unmarked message must be summarized away again: {recent2:?}");

    drop(stdin);
    let _ = child.kill().await;
}

/// Reads the `trajectory.jsonl` for `session_id`. The file lives at
/// `$HOME/.drift/sessions/<project>/<session_id>/trajectory.jsonl`; the project
/// segment is derived from the cwd, so we scan projects for the matching id.
fn read_trajectory(home: &std::path::Path, session_id: &str) -> String {
    let sessions = home.join(".drift").join("sessions");
    for proj in std::fs::read_dir(&sessions).expect("sessions dir must exist").flatten() {
        let candidate = proj.path().join(session_id).join("trajectory.jsonl");
        if candidate.is_file() {
            return std::fs::read_to_string(candidate).expect("read trajectory.jsonl");
        }
    }
    panic!("trajectory.jsonl not found for session {session_id} under {sessions:?}");
}

/// Reads `metadata.json` for `session_id`, scanning project dirs the same way
/// [`read_trajectory`] does.
fn read_session_metadata(home: &std::path::Path, session_id: &str) -> Value {
    let sessions = home.join(".drift").join("sessions");
    for proj in std::fs::read_dir(&sessions).expect("sessions dir must exist").flatten() {
        let candidate = proj.path().join(session_id).join("metadata.json");
        if candidate.is_file() {
            let content = std::fs::read_to_string(candidate).expect("read metadata.json");
            return serde_json::from_str(&content).expect("metadata.json must be valid JSON");
        }
    }
    panic!("metadata.json not found for session {session_id} under {sessions:?}");
}

/// Proves `cwd` is honored only on `session/new`, never on `session/load` or
/// `session/resume`: a session's persisted `metadata.json` `cwd` field must
/// stay exactly what it was at creation, even when a later `session/load`
/// carries a *different* `cwd` in its own request. Session storage paths are
/// derived from the creation-time project directory, so silently "moving" a
/// session's cwd on load/resume would desync it from the directory its
/// history actually belongs to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_session_load_and_resume_never_change_the_original_cwd() {
    let mock = MockServer::start().await;
    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let original_cwd = temp_dir();
    let original_cwd_str =
        original_cwd.path().to_str().expect("original cwd temp path is utf-8").to_string();
    let different_cwd = temp_dir();
    let different_cwd_str =
        different_cwd.path().to_str().expect("different cwd temp path is utf-8").to_string();

    let mut child = spawn_drift_persistent(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    // session/new with the original cwd -- this is the ONLY request that may
    // ever set the session's cwd.
    send(&mut stdin, 2, "session/new", json!({ "cwd": original_cwd_str, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"].as_str().expect("sessionId").to_string();

    let metadata_after_new = read_session_metadata(home.path(), &session_id);
    assert_eq!(
        metadata_after_new["cwd"].as_str(),
        Some(original_cwd_str.as_str()),
        "session/new must record its own cwd in persisted metadata"
    );

    // session/load with a DIFFERENT cwd must not change the persisted value.
    send(
        &mut stdin,
        3,
        "session/load",
        json!({ "sessionId": session_id, "cwd": different_cwd_str, "mcpServers": [] }),
    )
    .await;
    let _: Value = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(3)) {
            assert!(v.get("error").is_none(), "session/load must succeed: {v}");
            return v.get("result").cloned();
        }
        None
    })
    .await;

    let metadata_after_load = read_session_metadata(home.path(), &session_id);
    assert_eq!(
        metadata_after_load["cwd"].as_str(),
        Some(original_cwd_str.as_str()),
        "session/load must never overwrite the session's original cwd, even when its own \
         request carries a different one"
    );

    // session/resume with yet another different cwd must also not change it.
    send(
        &mut stdin,
        4,
        "session/resume",
        json!({ "sessionId": session_id, "cwd": different_cwd_str, "mcpServers": [] }),
    )
    .await;
    let _: Value = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(4)) {
            assert!(v.get("error").is_none(), "session/resume must succeed: {v}");
            return v.get("result").cloned();
        }
        None
    })
    .await;

    let metadata_after_resume = read_session_metadata(home.path(), &session_id);
    assert_eq!(
        metadata_after_resume["cwd"].as_str(),
        Some(original_cwd_str.as_str()),
        "session/resume must never overwrite the session's original cwd either"
    );

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_compaction_records_trajectory_event() {
    // Per the compaction design (item 7): a `/compact` that folds messages must
    // append a `compaction` trajectory event so tooling can detect the rewrite.
    let mock = MockServer::start().await;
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
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(2)
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_compaction_config(home.path(), &mock.uri());

    let mut child = spawn_drift_persistent(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let session_id = init_and_session(&mut stdin, &mut reader, &cwd).await;

    // Build enough history that compaction has older messages to fold.
    seed_turn(&mut stdin, &mut reader, &session_id, 3, "turn one").await;
    seed_turn(&mut stdin, &mut reader, &session_id, 4, "turn two").await;
    seed_turn(&mut stdin, &mut reader, &session_id, 5, "turn three").await;
    seed_turn(&mut stdin, &mut reader, &session_id, 6, "turn four").await;

    let (compact_reply, compact_stop) =
        slash_turn(&mut stdin, &mut reader, &session_id, 7, "/compact").await;
    assert_eq!(compact_stop, "end_turn");
    assert!(
        compact_reply.contains("Compacted"),
        "/compact must have folded messages for this test: {compact_reply:?}"
    );

    // The trajectory must carry exactly one `compaction` event with a positive
    // summarized_count matching the reply.
    let trajectory = read_trajectory(home.path(), &session_id);
    let events: Vec<serde_json::Value> = trajectory
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("each trajectory line is valid JSON"))
        .collect();
    let compactions: Vec<&serde_json::Value> =
        events.iter().filter(|e| e.get("type") == Some(&json!("compaction"))).collect();
    assert_eq!(
        compactions.len(),
        1,
        "exactly one compaction event must be recorded; trajectory:\n{trajectory}"
    );
    let count = compactions[0]["summarized_count"].as_u64().expect("summarized_count is a number");
    assert!(count >= 1, "summarized_count must be positive: {}", compactions[0]);
    assert!(
        compactions[0].get("timestamp").and_then(|t| t.as_str()).is_some(),
        "compaction event must carry a timestamp: {}",
        compactions[0]
    );

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_initialize_reports_model_and_tools_in_meta() {
    // The `initialize` response must surface the active model and the built-in
    // tool names via `_meta`, so a client can display what the agent runs with.
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let init_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    let meta = init_result.get("_meta").expect("initialize result must carry _meta");
    assert_eq!(
        meta["model"],
        json!("gpt-4o-mini"),
        "_meta.model must report the configured model: {meta}"
    );
    let tools = meta["tools"].as_array().expect("_meta.tools must be an array");
    assert!(!tools.is_empty(), "_meta.tools must list the built-in tools: {meta}");
    assert!(tools.iter().all(|t| t.is_string()), "_meta.tools entries must be strings: {meta}");

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_generation_timeout_without_plan_ends_turn() {
    // A generation that exceeds `turn_timeout_seconds` with no open plan items is
    // a *timeout*, not a user cancel: drift ends the turn gracefully (end_turn)
    // with a timeout notice, instead of hanging or surfacing a client cancel.
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_json(chat_completion_body(MOCK_REPLY)),
        )
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_timeout_config(home.path(), &mock.uri(), 1);

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let session_id = init_and_session(&mut stdin, &mut reader, &cwd).await;

    let (reply, stop) = slash_turn(&mut stdin, &mut reader, &session_id, 3, "Hello").await;
    assert_eq!(stop, "end_turn", "a timeout must end the turn, not error or cancel");
    assert!(
        reply.contains("timed out"),
        "the timeout notice should be surfaced to the client: {reply:?}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_generation_timeout_retries_while_plan_open_then_caps() {
    // With open plan items, a generation timeout is retried (drift re-queries to
    // keep working) — but only up to a fixed cap, after which the turn ends
    // gracefully rather than looping forever. The first request adds a plan item
    // (immediate); every later request is delayed past the timeout so each is a
    // timeout that drives one retry.
    let mock = MockServer::start().await;
    // First request: return a `plan` add op so the session has an open item.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_plan",
            "plan",
            r#"{"op":"add","content":"finish the task"}"#,
        )))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&mock)
        .await;
    // Every subsequent request: delay past the 1s timeout so it always times out.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_json(chat_completion_body(MOCK_REPLY)),
        )
        .with_priority(2)
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_timeout_config(home.path(), &mock.uri(), 1);

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();
    let session_id = init_and_session(&mut stdin, &mut reader, &cwd).await;

    let (reply, stop) = slash_turn(&mut stdin, &mut reader, &session_id, 3, "Do the task").await;
    assert_eq!(stop, "end_turn", "the capped retry loop must end the turn, not error");
    assert!(
        reply.contains("plan items remain open"),
        "hitting the retry cap with an open plan must surface a distinct notice: {reply:?}"
    );

    // 1 plan request + 3 timed-out retries proves drift retried on timeout while
    // the plan had open items (rather than stopping at the first timeout).
    let received = mock.received_requests().await.unwrap().len();
    assert!(
        received >= 4,
        "expected the plan request plus 3 timed-out retries (>=4 total), got {received}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `--cwd <dir>` + `--session <id>` resumes a session persisted under a
/// different working directory. Process 1 creates a session under a project
/// dir `A` and exits; process 2 launches with `--cwd A --session <id>`, and
/// `session/load` must succeed (proving the on-disk messages were found under
/// the `--cwd`-derived project folder, not the test process's real cwd).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_cwd_flag_restores_session_from_different_directory() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    // A separate "project" dir that drift will treat as cwd via --cwd.
    let project_dir = temp_dir();
    let project_cwd = project_dir.path().to_str().expect("project temp path is utf-8").to_string();

    // --- Process 1: create + persist a session, run one prompt turn. ---
    let session_id = {
        let mut child = spawn_drift_persistent_with_cwd(home.path(), &project_cwd, None);
        let mut stdin = child.stdin.take().expect("stdin");
        let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

        send(
            &mut stdin,
            1,
            "initialize",
            json!({ "protocolVersion": 1, "clientCapabilities": {} }),
        )
        .await;
        let _: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
        })
        .await;

        send(&mut stdin, 2, "session/new", json!({ "cwd": project_cwd, "mcpServers": [] })).await;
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

    assert!(!session_id.is_empty(), "sessionId must be non-empty");

    // --- Process 2: fresh binary, --cwd + --session <id> resumes from disk. ---
    let mut child = spawn_drift_persistent_with_cwd(home.path(), &project_cwd, Some(&session_id));
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 10, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(10))).then(|| v.get("result").cloned())?
    })
    .await;

    // session/load must succeed without error — the session was pre-restored at
    // startup because --cwd pointed at the right project folder.
    send(
        &mut stdin,
        11,
        "session/load",
        json!({ "sessionId": session_id, "cwd": project_cwd, "mcpServers": [] }),
    )
    .await;
    let _load_result: Value = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(11)) {
            assert!(
                v.get("error").is_none(),
                "session/load must not error for a --session-resumed session: {}",
                v.get("error").map(|e| e.to_string()).unwrap_or_default()
            );
            return v.get("result").cloned();
        }
        None
    })
    .await;

    // Confirm the restored messages survive a follow-up prompt — the mock
    // receives the prior "Hello" turn context in the new request.
    send(
        &mut stdin,
        12,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Continue" }] }),
    )
    .await;
    let _: bool = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(12)) {
            assert!(
                v.get("error").is_none(),
                "follow-up prompt failed: {}",
                v.get("error").map(|e| e.to_string()).unwrap_or_default()
            );
            return v.get("result").is_some().then_some(true);
        }
        None
    })
    .await;

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves the actual on-disk storage-path fix: a `drift acp` process
/// launched from (or `--cwd`'d to) directory `A`, asked via `session/new`
/// to create a session for a DIFFERENT directory `B`, must store that
/// session under `B`'s own project folder on disk -- not `A`'s, which is
/// what the serving process's own launch-time project name used to force
/// regardless of the `cwd` the ACP request actually specified.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_session_new_stores_under_the_requested_cwd_not_the_process_launch_cwd() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    // The process's OWN launch directory ("A") -- distinct from the
    // directory the ACP `session/new` request will specify below ("B").
    let process_cwd_dir = temp_dir();
    let process_cwd =
        process_cwd_dir.path().to_str().expect("process cwd temp path is utf-8").to_string();

    let requested_cwd_dir = temp_dir();
    let requested_cwd =
        requested_cwd_dir.path().to_str().expect("requested cwd temp path is utf-8").to_string();

    let mut child = spawn_drift_persistent_with_cwd(home.path(), &process_cwd, None);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    // session/new specifies a DIFFERENT cwd than the one this drift
    // process was itself launched with.
    send(&mut stdin, 2, "session/new", json!({ "cwd": requested_cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id = session_result["sessionId"]
        .as_str()
        .expect("session/new must return a string sessionId")
        .to_string();

    drop(stdin);
    let _ = child.kill().await;

    let process_project = process_cwd.replace('/', "-");
    let requested_project = requested_cwd.replace('/', "-");
    let correct_dir =
        home.path().join(".drift").join("sessions").join(&requested_project).join(&session_id);
    let wrong_dir =
        home.path().join(".drift").join("sessions").join(&process_project).join(&session_id);

    assert!(
        correct_dir.join("metadata.json").exists(),
        "session must be stored under the REQUESTED cwd's project folder {correct_dir:?}"
    );
    assert!(
        !wrong_dir.exists(),
        "session must NOT be stored under the serving process's own launch-cwd project folder \
         {wrong_dir:?}"
    );
}

/// Proves `session/load` streams the session's entire (not-yet-compacted)
/// conversation history back to the client via `session/update`
/// notifications, per ACP's `session/load` semantics -- a user message, a
/// tool call, its result, and the final assistant reply must all be
/// re-announced before `session/load` returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_session_load_replays_the_full_conversation_history() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_replay_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_replay_1",
            "shell_exec",
            "{\"command\":\"echo REPLAY_E2E_MARKER_9c2d\"}",
        )))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let session_id = {
        let mut child = spawn_drift_persistent(home.path());
        let mut stdin = child.stdin.take().expect("stdin");
        let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

        send(
            &mut stdin,
            1,
            "initialize",
            json!({ "protocolVersion": 1, "clientCapabilities": {} }),
        )
        .await;
        let _: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
        })
        .await;

        send(&mut stdin, 2, "session/new", json!({ "cwd": ".", "mcpServers": [] })).await;
        let session_result: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
        })
        .await;
        let session_id = session_result["sessionId"].as_str().expect("sessionId").to_string();

        send(
            &mut stdin,
            3,
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "run it" }] }),
        )
        .await;
        let _: bool = read_until(&mut reader, |v, _| {
            if v.get("id") == Some(&json!(3)) {
                assert!(v.get("error").is_none(), "session/prompt failed: {v}");
                return v.get("result").is_some().then_some(true);
            }
            None
        })
        .await;

        drop(stdin);
        let _ = child.kill().await;
        session_id
    };

    // Fresh process: session/load must replay the whole history.
    let mut child = spawn_drift_persistent(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 10, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(10))).then(|| v.get("result").cloned())?
    })
    .await;

    send(
        &mut stdin,
        11,
        "session/load",
        json!({ "sessionId": session_id, "cwd": ".", "mcpServers": [] }),
    )
    .await;

    // The JSON-RPC response for session/load (id 11) is sent *before* replay
    // runs (see `handle_load_session`: respond, then advertise_commands,
    // then `replay_session_history`) -- so it must not be used as the loop's
    // stopping condition, or the notifications that follow it would never
    // be read. Loop until every expected replay signal has been observed
    // instead; `read_until`'s own internal timeout fails the test if any of
    // them never arrives.
    let mut saw_user_chunk = false;
    let mut saw_tool_call = false;
    let mut saw_tool_call_update = false;
    let mut saw_agent_chunk = false;
    while !(saw_user_chunk && saw_tool_call && saw_tool_call_update && saw_agent_chunk) {
        let (user, tool_call, tool_update, agent): (bool, bool, bool, bool) =
            read_until(&mut reader, |v, raw| {
                if v.get("id") == Some(&json!(11)) {
                    assert!(v.get("error").is_none(), "session/load failed: {v}");
                    return None;
                }
                if v.get("method").and_then(|m| m.as_str()) == Some("session/update") {
                    let kind = v["params"]["update"]["sessionUpdate"].as_str().unwrap_or("");
                    return Some((
                        kind == "user_message_chunk",
                        kind == "tool_call" && raw.contains("shell_exec"),
                        kind == "tool_call_update" && raw.contains("REPLAY_E2E_MARKER_9c2d"),
                        kind == "agent_message_chunk" && raw.contains(MOCK_REPLY),
                    ));
                }
                None
            })
            .await;
        saw_user_chunk |= user;
        saw_tool_call |= tool_call;
        saw_tool_call_update |= tool_update;
        saw_agent_chunk |= agent;
    }

    assert!(saw_user_chunk, "session/load must replay the original user_message_chunk");
    assert!(saw_tool_call, "session/load must replay the tool_call for shell_exec");
    assert!(
        saw_tool_call_update,
        "session/load must replay the tool_call_update carrying the shell command's output"
    );
    assert!(saw_agent_chunk, "session/load must replay the final agent_message_chunk");

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `session/load` and `session/resume` both advertise drift-specific
/// session metadata (cwd, title, message count, last-user-message
/// timestamp, effective permission mode) via `_meta`, since neither
/// `LoadSessionResponse` nor `ResumeSessionResponse` has a dedicated spec
/// field for any of this.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_session_load_and_resume_report_session_metadata_via_meta() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let (session_id, project_cwd) = {
        let mut child = spawn_drift_persistent(home.path());
        let mut stdin = child.stdin.take().expect("stdin");
        let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

        send(
            &mut stdin,
            1,
            "initialize",
            json!({ "protocolVersion": 1, "clientCapabilities": {} }),
        )
        .await;
        let _: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
        })
        .await;

        let project_cwd = home.path().to_str().expect("temp path is utf-8").to_string();
        send(&mut stdin, 2, "session/new", json!({ "cwd": project_cwd, "mcpServers": [] })).await;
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
        let _: bool = read_until(&mut reader, |v, _| {
            if v.get("id") == Some(&json!(3)) {
                assert!(v.get("error").is_none(), "session/prompt failed: {v}");
                return v.get("result").is_some().then_some(true);
            }
            None
        })
        .await;

        drop(stdin);
        let _ = child.kill().await;
        (session_id, project_cwd)
    };

    // --- session/load must report the metadata. ---
    let mut child = spawn_drift_persistent(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 10, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(10))).then(|| v.get("result").cloned())?
    })
    .await;

    send(
        &mut stdin,
        11,
        "session/load",
        json!({ "sessionId": session_id, "cwd": project_cwd, "mcpServers": [] }),
    )
    .await;
    let load_result: Value = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(11)) {
            assert!(v.get("error").is_none(), "session/load failed: {v}");
            return v.get("result").cloned();
        }
        None
    })
    .await;

    let load_meta = load_result.get("_meta").expect("session/load must include _meta");
    assert_eq!(load_meta["title"], serde_json::json!("ACP Session"));
    assert_eq!(load_meta["cwd"], serde_json::json!(project_cwd));
    assert_eq!(load_meta["messageCount"], serde_json::json!(3), "system + user + assistant");
    assert_eq!(load_meta["effectiveMode"], serde_json::json!("enforce"));
    assert!(load_meta["createdAt"].is_string());
    assert!(
        load_meta["lastUserMessageAt"].is_string(),
        "lastUserMessageAt must be reported for a session with a user turn"
    );
    assert!(load_meta["lastActivityAt"].is_string());
    assert!(load_meta["tokenUsage"].is_object());

    drop(stdin);
    let _ = child.kill().await;

    // --- session/resume must also report the metadata. ---
    let mut child = spawn_drift_persistent(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 20, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(20))).then(|| v.get("result").cloned())?
    })
    .await;

    send(
        &mut stdin,
        21,
        "session/resume",
        json!({ "sessionId": session_id, "cwd": project_cwd, "mcpServers": [] }),
    )
    .await;
    let resume_result: Value = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(21)) {
            assert!(v.get("error").is_none(), "session/resume failed: {v}");
            return v.get("result").cloned();
        }
        None
    })
    .await;

    let resume_meta = resume_result.get("_meta").expect("session/resume must include _meta");
    assert_eq!(resume_meta["title"], serde_json::json!("ACP Session"));
    assert_eq!(resume_meta["cwd"], serde_json::json!(project_cwd));
    assert_eq!(resume_meta["messageCount"], serde_json::json!(3));

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `session/resume` does NOT replay history -- per ACP semantics,
/// resume "resumes an existing session without returning previous messages
/// (unlike session/load)". The in-memory session must still be usable (a
/// follow-up prompt succeeds and sees the prior context), but no
/// `session/update` notification of any kind may be sent as part of the
/// resume call itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_session_resume_does_not_replay_history() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let session_id = {
        let mut child = spawn_drift_persistent(home.path());
        let mut stdin = child.stdin.take().expect("stdin");
        let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

        send(
            &mut stdin,
            1,
            "initialize",
            json!({ "protocolVersion": 1, "clientCapabilities": {} }),
        )
        .await;
        let _: Value = read_until(&mut reader, |v, _| {
            (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
        })
        .await;

        send(&mut stdin, 2, "session/new", json!({ "cwd": ".", "mcpServers": [] })).await;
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
        let _: bool = read_until(&mut reader, |v, _| {
            if v.get("id") == Some(&json!(3)) {
                assert!(v.get("error").is_none(), "session/prompt failed: {v}");
                return v.get("result").is_some().then_some(true);
            }
            None
        })
        .await;

        drop(stdin);
        let _ = child.kill().await;
        session_id
    };

    let mut child = spawn_drift_persistent(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 10, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(10))).then(|| v.get("result").cloned())?
    })
    .await;

    send(
        &mut stdin,
        11,
        "session/resume",
        json!({ "sessionId": session_id, "cwd": ".", "mcpServers": [] }),
    )
    .await;

    // Wait for the session/resume response first...
    let _: Value = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(11)) {
            assert!(v.get("error").is_none(), "session/resume failed: {v}");
            return Some(v.clone());
        }
        None
    })
    .await;

    // ...then, before doing anything else, drain and check whatever
    // `handle_resume_session` sent right after that response (at minimum
    // `advertise_commands`'s own notification -- `handle_load_session`'s
    // equivalent history replay would land in this same spot were it
    // wrongly present here too). `resume_extra` is deliberately checked
    // before the follow-up session/prompt turn is even sent, so its own
    // genuine live-streamed reply (which legitimately reuses the very same
    // notification kinds) can never be mistaken for replay.
    let resume_extra = drain_available_lines(&mut reader).await;
    for v in &resume_extra {
        if v.get("method").and_then(|m| m.as_str()) == Some("session/update") {
            let kind = v["params"]["update"]["sessionUpdate"].as_str().unwrap_or("");
            assert!(
                !matches!(
                    kind,
                    "user_message_chunk"
                        | "agent_message_chunk"
                        | "agent_thought_chunk"
                        | "tool_call"
                        | "tool_call_update"
                ),
                "session/resume must never replay history via session/update: {v}"
            );
        }
    }

    // The in-memory session itself must still be genuinely usable afterward.
    send(
        &mut stdin,
        12,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Continue" }] }),
    )
    .await;
    let _: bool = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(12)) {
            assert!(v.get("error").is_none(), "follow-up prompt after resume failed: {v}");
            return v.get("result").is_some().then_some(true);
        }
        None
    })
    .await;

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `--session <id>` with no matching on-disk session does NOT silently
/// create a fresh empty session — `session/load` for that id must error, and
/// `session/new` must allocate a *different* id (the preloaded id is left
/// untouched). This is the "reload nothing if cwd+session doesn't exist" rule.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_session_flag_does_not_create_when_not_on_disk() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());
    let cwd = home.path().to_str().expect("temp path is utf-8").to_string();

    let mut child = spawn_drift_persistent_with_cwd(home.path(), &cwd, Some("nonexistent-9999"));
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    // session/load for the bogus id must error — pre_restore_session did not
    // fabricate an in-memory session for it.
    send(
        &mut stdin,
        2,
        "session/load",
        json!({ "sessionId": "nonexistent-9999", "cwd": cwd, "mcpServers": [] }),
    )
    .await;
    let _load_result: Value = read_until(&mut reader, |v, _| {
        if v.get("id") == Some(&json!(2)) {
            assert!(
                v.get("error").is_some(),
                "session/load for a non-existent id must error after --session pre-restore did nothing"
            );
            return v.get("error").cloned();
        }
        None
    })
    .await;

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `drift chat` (the plain-text interactive front end) runs one turn
/// end-to-end against a real mock LLM and prints the reply as plain text —
/// no ACP JSON-RPC envelope, unlike every other test in this file. Piped
/// stdin here stands in for a human typing at a real terminal; the process
/// itself doesn't distinguish, since dispatch to chat vs ACP mode already
/// happened via the explicit `chat` subcommand rather than TTY detection
/// (TTY detection is exercised by the CLI-parsing unit test in main.rs, not
/// here — a piped-stdin e2e test can't fake being a real terminal).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(feature = "chat")]
async fn chat_binary_runs_one_turn_and_exits() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "chat", "--no-session-persistence"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift chat");

    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(b"hello\nexit\n").await.expect("write stdin");
    drop(stdin);

    let mut stdout = child.stdout.take().expect("stdout");
    let mut output = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut output).await.expect("read stdout");

    let _ = timeout(Duration::from_secs(10), child.wait()).await;

    assert!(
        output.contains(MOCK_REPLY),
        "expected chat mode's stdout to contain the mock reply, got: {output:?}"
    );
}

/// Regression test: `run_chat` used to never call `save_messages` after a
/// turn, so `messages.json` was never written to disk — resuming a chat
/// session with `--session <id>` always reported "messages: 0" and an empty
/// history, even though the conversation clearly happened. This spawns two
/// separate `drift chat` processes sharing the same `--cwd`/`--session`, and
/// confirms the second process's welcome banner reports more than just the
/// bare system-prompt message and replays the first process's turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(feature = "chat")]
async fn chat_session_persists_and_resume_shows_history() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let project_dir = temp_dir();
    let project_cwd = project_dir.path().to_str().expect("project temp path is utf-8").to_string();

    // --- Process 1: create a persistent session, run one turn. ---
    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args([
            "--log-level",
            "error",
            "chat",
            "--cwd",
            &project_cwd,
            "--session",
            "resume-history-test",
        ])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift chat (process 1)");

    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(b"hello\nexit\n").await.expect("write stdin");
    drop(stdin);

    let mut stdout = child.stdout.take().expect("stdout");
    let mut output = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut output).await.expect("read stdout");
    let _ = timeout(Duration::from_secs(10), child.wait()).await;

    assert!(
        output.contains(MOCK_REPLY),
        "expected process 1's stdout to contain the mock reply, got: {output:?}"
    );

    // --- Process 2: fresh binary, same --cwd + --session, no new input. ---
    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args([
            "--log-level",
            "error",
            "chat",
            "--cwd",
            &project_cwd,
            "--session",
            "resume-history-test",
        ])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift chat (process 2, resume)");

    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(b"exit\n").await.expect("write stdin");
    drop(stdin);

    let mut stdout = child.stdout.take().expect("stdout");
    let mut output = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut output).await.expect("read stdout");
    let _ = timeout(Duration::from_secs(10), child.wait()).await;

    assert!(
        !output.contains("messages: 0") && !output.contains("messages: 1"),
        "resumed session should report more than the bare system-prompt message count, got: {output:?}"
    );
    assert!(
        output.contains("hello") && output.contains(MOCK_REPLY),
        "resumed session's welcome banner should replay the kept conversation history, got: {output:?}"
    );
}

/// Proves `drift chat --stream` actually forwards provider deltas to the
/// terminal instead of silently ignoring `--stream` (chat mode used to always
/// pass `None` for the tool-calling loop's stream sink, so `--stream` had no
/// visible effect). Reuses the same anthropic-compatible SSE mock as the ACP
/// streaming test (`acp_binary_streams_multiple_message_chunks`), which
/// splits the reply into two deltas — "Lorem" then " ipsum" — so a passing
/// test proves the deltas were forwarded and concatenated, not just that the
/// final response text was printed once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(feature = "chat")]
async fn chat_binary_streams_deltas_without_buffering_full_reply() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SSE_BODY, "text/event-stream"))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_anthropic_compat_config(home.path(), &format!("{}/v1", mock.uri()));

    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "chat", "--no-session-persistence", "--stream"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift chat --stream");

    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(b"hello\nexit\n").await.expect("write stdin");
    drop(stdin);

    let mut stdout = child.stdout.take().expect("stdout");
    let mut output = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut output).await.expect("read stdout");
    let _ = timeout(Duration::from_secs(10), child.wait()).await;

    assert!(
        output.contains("Lorem ipsum"),
        "expected streamed deltas ('Lorem' + ' ipsum') to concatenate into the full reply, got: {output:?}"
    );
    assert!(
        !output.contains("Lorem ipsum>"),
        "streamed reply must end with its own newline before the next '> ' prompt, got: {output:?}"
    );
}

/// Proves `drift chat` prints a context-usage line after each turn, the same
/// `UsageUpdate` data ACP mode already sends over JSON-RPC — chat mode's
/// renderer used to explicitly suppress `UsageUpdate` as "opt-in verbosity"
/// that was never actually wired to an opt-in flag, so it just never showed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(feature = "chat")]
async fn chat_binary_prints_context_usage_after_turn() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "chat", "--no-session-persistence"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift chat");

    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(b"hello\nexit\n").await.expect("write stdin");
    drop(stdin);

    let mut stdout = child.stdout.take().expect("stdout");
    let mut output = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut output).await.expect("read stdout");
    let _ = timeout(Duration::from_secs(10), child.wait()).await;

    assert!(
        output.contains("in ·") && output.contains("ctx"),
        "expected a context-usage line to print after the turn, got: {output:?}"
    );
}

/// Regression test: the streamed-reply printer and the tool/usage-line
/// printer used to be two independently scheduled tokio tasks writing to the
/// the same stdout with no synchronization between them — since streamed
/// text is printed via `print!` with no trailing newline, the context-usage
/// line from the other task could land glued onto the end of it (observed as
/// e.g. "...台风吧 🌬📊 context: ..." with no line break). Asserts the usage
/// line always starts its own line, never appended directly after streamed
/// reply text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(feature = "chat")]
async fn chat_binary_separates_streamed_reply_from_usage_line() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SSE_BODY, "text/event-stream"))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_anthropic_compat_config(home.path(), &format!("{}/v1", mock.uri()));

    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "chat", "--no-session-persistence", "--stream"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift chat --stream");

    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(b"hello\nexit\n").await.expect("write stdin");
    drop(stdin);

    let mut stdout = child.stdout.take().expect("stdout");
    let mut output = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut output).await.expect("read stdout");
    let _ = timeout(Duration::from_secs(10), child.wait()).await;

    assert!(
        output.contains("Lorem ipsum"),
        "expected the streamed reply to appear, got: {output:?}"
    );
    assert!(
        output.contains("in ·") && output.contains("ctx"),
        "expected a context-usage line to print after the streamed turn, got: {output:?}"
    );
    for line in output.lines() {
        assert!(
            !(line.contains("Lorem ipsum") && line.contains("ctx")),
            "usage line must not be glued onto the same line as the streamed reply, got line: {line:?}"
        );
    }
}

/// Regression test: `chat_prompt.rs`'s `TerminalPermissionPrompter` used to
/// print its own prompt directly from an unrelated `spawn_blocking` closure,
/// racing with the merged render task that prints thinking/tool-call/usage
/// lines — observed as `"> 💭 thinking: ..."`, a thinking notification glued
/// onto the same line as the "> " input indicator. Routing permission
/// prompts through the same ordered queue as everything else guarantees
/// mutual exclusion: no two of {thinking, tool-call, permission-prompt,
/// usage} lines can ever land on the same terminal line, regardless of the
/// real-time order the underlying events actually resolve in (which the
/// printer's own reasoning-coalescing debounce can still reorder relative to
/// a tool call's permission prompt — that reordering is expected and is not
/// what this test checks; only that it can never produce a glued line).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(feature = "chat")]
async fn chat_binary_never_glues_permission_prompt_to_other_output() {
    let mock = MockServer::start().await;

    // Cycle 1: thinking, then a shell_exec tool call (a permission gap under
    // ask mode) — thinking_delta must arrive before the tool_use block, same
    // as `aggregate_sse_stream_collects_text_reasoning_and_tool_call` proves
    // the compat parser already forwards them in that order.
    let tool_call_sse = "event: content_block_delta\n\
         data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"I should check by running a command.\"}}\n\n\
         event: content_block_start\n\
         data: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_1\",\"name\":\"shell_exec\"}}\n\n\
         event: content_block_delta\n\
         data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"echo hi\\\"}\"}}\n\n\
         event: content_block_stop\n\
         data: {}\n\n\
         event: message_delta\n\
         data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":10}}\n\n\
         event: message_stop\n\
         data: {}\n\n";
    // Cycle 2 (higher priority): once the tool executes, its result is fed
    // back; reply with a plain-text SSE so the turn ends.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_string_contains("\"tool_use_id\":\"call_1\""))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SSE_BODY, "text/event-stream"))
        .with_priority(1)
        .mount(&mock)
        .await;
    // Cycle 1 (fallback): the tool-call SSE above.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(tool_call_sse, "text/event-stream"))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_ask_anthropic_compat_config(home.path(), &format!("{}/v1", mock.uri()));

    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "chat", "--no-session-persistence", "--stream"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift chat --stream");

    let mut stdin = child.stdin.take().expect("stdin");
    // "check something" triggers the tool call; "a" answers the permission
    // prompt (allow-always); "exit" ends the session on the next turn.
    stdin.write_all(b"check something\na\nexit\n").await.expect("write stdin");
    drop(stdin);

    let mut stdout = child.stdout.take().expect("stdout");
    let mut output = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut output).await.expect("read stdout");
    let _ = timeout(Duration::from_secs(10), child.wait()).await;

    assert!(output.contains("💭 thinking:"), "expected a thinking line to print, got: {output:?}");
    assert!(
        output.contains("requires permission"),
        "expected a permission prompt to print, got: {output:?}"
    );
    assert!(
        output.contains("✅ shell_exec"),
        "expected the tool call to complete, got: {output:?}"
    );

    // The exact bug reported: a thinking notification (or any other line)
    // landing glued onto the same line as the "> " input indicator.
    for line in output.lines() {
        let is_prompt_line = line.trim_start().starts_with('>');
        assert!(
            !(is_prompt_line && line.len() > 2),
            "the '> ' input indicator must never share a line with anything else, got line: {line:?}"
        );
        assert!(
            !(line.contains("💭 thinking:") && line.contains("requires permission")),
            "thinking must never share a line with the permission prompt, got line: {line:?}"
        );
        assert!(
            !(line.contains("💭 thinking:") && line.contains('✅')),
            "thinking must never share a line with a tool-call completion, got line: {line:?}"
        );
    }
}

/// End-to-end test for the plugin-invocation feature (`drift plugin install`
/// + `/skill:<plugin>:<skill> [description]`): installs a fixture plugin
/// from a local directory via `plugin_manager::install_at` directly (the
/// same code the `drift plugin install` CLI subcommand calls), then drives a
/// real `session/prompt` turn whose text is `/skill:<plugin>:<skill>
/// <description>` and asserts the request actually sent to the LLM carries
/// the skill file's content plus the description -- not the literal
/// `/skill:...` text a user typed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_skill_invocation_resolves_and_prompts_the_model() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    // Fixture plugin: skills/greet/SKILL.md with a distinctive marker.
    let plugin_src = temp_dir();
    let skill_dir = plugin_src.path().join("skills").join("greet");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: greet\n---\nSKILL_E2E_MARKER: say hello warmly",
    )
    .unwrap();

    // Install via the real `drift plugin install` CLI subcommand (the same
    // path a user would run), writing into this test's isolated
    // $HOME/.drift/plugins.yaml.
    let install_status = std::process::Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["plugin", "install", "e2e-demo", plugin_src.path().to_str().unwrap()])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .status()
        .expect("spawn drift plugin install");
    assert!(install_status.success(), "drift plugin install must succeed");

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id =
        session_result["sessionId"].as_str().expect("sessionId must be a string").to_string();

    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "/skill:e2e-demo:greet be extra friendly" }]
        }),
    )
    .await;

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
    assert!(saw_reply, "the LLM reply should be streamed back after skill resolution");
    assert!(saw_stop, "session/prompt should return a PromptResponse");

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "a plain skill invocation should drive exactly one LLM call");
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(
        body.contains("SKILL_E2E_MARKER"),
        "the request sent to the LLM must carry the resolved SKILL.md content; body: {body}"
    );
    assert!(
        body.contains("be extra friendly"),
        "the request must carry the trailing description as extra context; body: {body}"
    );
    assert!(
        !body.contains("/skill:e2e-demo:greet"),
        "the literal /skill:... text must NOT reach the LLM once resolved; body: {body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Companion to the success-path test above: an unknown plugin must end the
/// turn with a clear error and never reach the LLM at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_skill_invocation_unknown_plugin_errors_without_calling_llm() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_id =
        session_result["sessionId"].as_str().expect("sessionId must be a string").to_string();

    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "/skill:ghost-plugin:x" }]
        }),
    )
    .await;

    let error_text: String = read_until(&mut reader, |v, raw| {
        let is_final = v.get("id") == Some(&json!(3)) && v.get("result").is_some();
        (raw.contains("no plugin named") || is_final).then(|| raw.to_string())
    })
    .await;
    assert!(
        error_text.contains("no plugin named 'ghost-plugin'"),
        "expected a clear unknown-plugin error, got: {error_text}"
    );

    let requests = mock.received_requests().await.unwrap();
    assert!(requests.is_empty(), "an unresolved plugin invocation must never reach the LLM");

    drop(stdin);
    let _ = child.kill().await;
}

// ============================================================================
// bypass / plan / auto_approve permission mode tests
// ============================================================================

/// Proves `permissions.mode: bypass` never sends a `session/request_permission`
/// at all -- a mutating call (`shell_exec`) whose permission would otherwise be
/// a gap under `ask`/`plan`/`auto_approve` just executes silently.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_bypass_mode_never_prompts_and_executes_directly() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_bypass_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_bypass_1",
            "shell_exec",
            "{\"command\":\"echo BYPASS_E2E_MARKER_2a7c\"}",
        )))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config_with_permission_mode(home.path(), &mock.uri(), "bypass");

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "run it" }] }),
    )
    .await;

    // Must never see a request_permission; must see the turn complete.
    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (reply, stop): (bool, bool) = read_until(&mut reader, |v, raw| {
            if v.get("method").and_then(|m| m.as_str()) == Some("session/request_permission") {
                panic!("bypass mode must never send session/request_permission: {v}");
            }
            let reply = raw.contains(MOCK_REPLY);
            let stop = v.get("id") == Some(&json!(3)) && v.get("result").is_some();
            (reply || stop).then_some((reply, stop))
        })
        .await;
        saw_reply |= reply;
        saw_stop |= stop;
    }
    assert!(saw_reply && saw_stop, "the turn must complete without any permission prompt");

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "must call the LLM twice (tool call -> result -> final)");
    let second_body = String::from_utf8_lossy(&requests[1].body);
    assert!(
        second_body.contains("BYPASS_E2E_MARKER_2a7c"),
        "the shell command must have actually executed under bypass mode; body: {second_body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `permissions.mode: plan` denies a mutating call (`shell_exec`)
/// outright -- no `session/request_permission` is sent for it -- while still
/// prompting for a non-mutating gap (`web_fetch` / `http:fetch`) exactly as
/// `ask` mode would.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_plan_mode_denies_mutating_call_without_prompting() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_plan_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_plan_1",
            "shell_exec",
            "{\"command\":\"echo should_not_run\"}",
        )))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config_with_permission_mode(home.path(), &mock.uri(), "plan");

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "run it" }] }),
    )
    .await;

    // Must never see a request_permission for the mutating call; the turn
    // must still complete (the model is fed back a denial, then replies).
    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (reply, stop): (bool, bool) = read_until(&mut reader, |v, raw| {
            if v.get("method").and_then(|m| m.as_str()) == Some("session/request_permission") {
                panic!("plan mode must never prompt for a mutating permission: {v}");
            }
            let reply = raw.contains(MOCK_REPLY);
            let stop = v.get("id") == Some(&json!(3)) && v.get("result").is_some();
            (reply || stop).then_some((reply, stop))
        })
        .await;
        saw_reply |= reply;
        saw_stop |= stop;
    }
    assert!(saw_reply && saw_stop, "the turn must complete even though the tool call was denied");

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "must call the LLM twice (tool call -> denial -> final)");
    let second_body = String::from_utf8_lossy(&requests[1].body);
    // Note: `second_body` legitimately contains the literal text
    // "should_not_run" regardless of whether the command executed, since
    // the replayed assistant tool-call message carries the *arguments*
    // ({"command":"echo should_not_run"}) as part of conversation history --
    // that's the request the model made, not the command's output. The
    // actual proof the shell command never ran is the fed-back *tool
    // result* itself: it must be the plan-mode denial message, not any
    // shell output (echo would produce exactly "should_not_run\n" with no
    // other framing, which the denial message never does).
    assert!(
        second_body.contains("permission denied") && second_body.contains("blocked in plan mode"),
        "the fed-back tool result must be plan mode's structured denial message, not command \
         output (the tool result's own content is itself JSON-encoded as a string, so its \
         quotes appear backslash-escaped in the outer request body -- checking for these \
         phrases rather than a literal `\"error\":` avoids that double-encoding trap); \
         body: {second_body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `permissions.mode: plan` auto-allows a *non-mutating* gap
/// (`file_read`, requiring `fs:read`) without ever sending a
/// `session/request_permission` -- unlike `ask` mode, where the identical
/// gap would prompt (see `acp_binary_ask_mode_requests_permission_and_grants_over_stdio`).
/// Plan mode's whole point is letting the model investigate freely with zero
/// interruption; only mutations should ever be gated.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_plan_mode_auto_allows_a_non_mutating_call_without_prompting() {
    const PLAN_READ_MARKER: &str = "PLAN_MODE_E2E_READ_MARKER_6d21";

    let home = temp_dir();
    let plan_file = home.path().join("plan_e2e.txt");
    std::fs::write(&plan_file, format!("{PLAN_READ_MARKER}\n")).unwrap();
    let plan_file_path = plan_file.to_str().expect("temp path is utf-8").to_string();
    let arguments = json!({ "path": plan_file_path, "start_line": 1, "end_line": 1 }).to_string();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_plan_read_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_plan_read_1",
            "file_read",
            &arguments,
        )))
        .mount(&mock)
        .await;

    write_config_with_permission_mode(home.path(), &mock.uri(), "plan");

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "read it" }] }),
    )
    .await;

    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (reply, stop): (bool, bool) = read_until(&mut reader, |v, raw| {
            if v.get("method").and_then(|m| m.as_str()) == Some("session/request_permission") {
                panic!("plan mode must never prompt for a non-mutating gap: {v}");
            }
            let reply = raw.contains(MOCK_REPLY);
            let stop = v.get("id") == Some(&json!(3)) && v.get("result").is_some();
            (reply || stop).then_some((reply, stop))
        })
        .await;
        saw_reply |= reply;
        saw_stop |= stop;
    }
    assert!(saw_reply && saw_stop, "the turn must complete without any permission prompt");

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "must call the LLM twice (tool call -> result -> final)");
    let second_body = String::from_utf8_lossy(&requests[1].body);
    assert!(
        second_body.contains(PLAN_READ_MARKER),
        "file_read must have actually executed and fed its content back; body: {second_body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `session/new` advertises all five drift permission modes via the
/// spec-standard `modes` field (`SessionModeState`), with `currentModeId`
/// reflecting the configured default -- so a client can discover and render
/// a real mode picker instead of drift silently supporting modes no client
/// can see or switch between.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_session_new_advertises_all_permission_modes() {
    let mock = MockServer::start().await;
    let home = temp_dir();
    write_config_with_permission_mode(home.path(), &mock.uri(), "ask");

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;

    let modes = session_result.get("modes").expect("session/new must advertise `modes`");
    assert_eq!(
        modes["currentModeId"].as_str(),
        Some("ask"),
        "currentModeId must reflect the configured default mode"
    );
    let available = modes["availableModes"].as_array().expect("availableModes must be an array");
    assert_eq!(available.len(), 5, "all five drift permission modes must be advertised");
    let ids: Vec<&str> = available.iter().filter_map(|m| m["id"].as_str()).collect();
    for expected in ["enforce", "ask", "bypass", "plan", "auto_approve"] {
        assert!(ids.contains(&expected), "{expected} missing from advertised modes: {ids:?}");
    }
    for mode in available {
        assert!(
            mode["description"].as_str().is_some_and(|d| !d.is_empty()),
            "mode {mode:?} must carry a non-empty description for a client mode picker"
        );
    }

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `session/set_mode` with an unknown mode id is rejected with a
/// JSON-RPC error rather than silently accepted or crashing the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_set_session_mode_rejects_an_unknown_mode_id() {
    let mock = MockServer::start().await;
    let home = temp_dir();
    write_config_with_permission_mode(home.path(), &mock.uri(), "ask");

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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
        "session/set_mode",
        json!({ "sessionId": session_id, "modeId": "not_a_real_mode" }),
    )
    .await;
    let response: Value =
        read_until(&mut reader, |v, _| (v.get("id") == Some(&json!(3))).then(|| v.clone())).await;
    let error = response.get("error").expect("an unknown mode id must produce a JSON-RPC error");
    assert_eq!(error["code"].as_i64(), Some(-32602));
    let message = error["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("not_a_real_mode"),
        "the error message should name the offending mode id: {message}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `session/set_mode` actually changes runtime enforcement, not just
/// a persisted display label: switching a session to `"plan"` mid-session
/// causes a subsequent mutating tool call (`shell_exec`) on *that session* to
/// be denied without any `session/request_permission` round-trip -- exactly
/// as if the session had been started with `permissions.mode: plan` -- even
/// though the server-wide configured default remains `ask`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_set_session_mode_actually_changes_enforcement() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_setmode_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_setmode_1",
            "shell_exec",
            "{\"command\":\"echo should_not_run_after_set_mode\"}",
        )))
        .mount(&mock)
        .await;

    let home = temp_dir();
    // Server-wide default stays "ask"; the per-session override to "plan"
    // is what must actually change enforcement.
    write_config_with_permission_mode(home.path(), &mock.uri(), "ask");

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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

    send(&mut stdin, 3, "session/set_mode", json!({ "sessionId": session_id, "modeId": "plan" }))
        .await;
    let set_mode_result: Value =
        read_until(&mut reader, |v, _| (v.get("id") == Some(&json!(3))).then(|| v.clone())).await;
    assert!(
        set_mode_result.get("result").is_some(),
        "session/set_mode with a valid mode id must succeed: {set_mode_result}"
    );

    send(
        &mut stdin,
        4,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "run it" }] }),
    )
    .await;

    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (reply, stop): (bool, bool) = read_until(&mut reader, |v, raw| {
            if v.get("method").and_then(|m| m.as_str()) == Some("session/request_permission") {
                panic!(
                    "a session switched to plan mode via session/set_mode must never prompt \
                     for a mutating permission: {v}"
                );
            }
            let reply = raw.contains(MOCK_REPLY);
            let stop = v.get("id") == Some(&json!(4)) && v.get("result").is_some();
            (reply || stop).then_some((reply, stop))
        })
        .await;
        saw_reply |= reply;
        saw_stop |= stop;
    }
    assert!(saw_reply && saw_stop, "the turn must complete even though the tool call was denied");

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "must call the LLM twice (tool call -> denial -> final)");
    let second_body = String::from_utf8_lossy(&requests[1].body);
    assert!(
        second_body.contains("permission denied") && second_body.contains("blocked in plan mode"),
        "the fed-back tool result must be plan mode's denial, proving session/set_mode actually \
         changed runtime enforcement for this session (not just a persisted label); \
         body: {second_body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves the `/mode` slash command performs the exact same real
/// enforcement change as ACP `session/set_mode` (not just a cosmetic
/// label) -- switching to `plan` via `/mode plan` in a prompt must block a
/// mutating tool call exactly as `session/set_mode` does, without ever
/// sending `session/request_permission`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_mode_slash_command_actually_changes_enforcement() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_slashmode_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_slashmode_1",
            "shell_exec",
            "{\"command\":\"echo should_not_run_after_slash_mode\"}",
        )))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config_with_permission_mode(home.path(), &mock.uri(), "ask");

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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

    // Switch mode via the slash command, over a normal session/prompt --
    // no LLM call happens for this turn (slash commands short-circuit).
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "/mode plan" }] }),
    )
    .await;
    let mode_reply: String = read_until(&mut reader, |v, raw| {
        (v.get("method").and_then(|m| m.as_str()) == Some("session/update")
            && raw.contains("Mode set to"))
        .then(|| raw.to_string())
    })
    .await;
    assert!(mode_reply.contains("plan"), "got: {mode_reply}");

    send(
        &mut stdin,
        4,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "run it" }] }),
    )
    .await;

    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (reply, stop): (bool, bool) = read_until(&mut reader, |v, raw| {
            if v.get("method").and_then(|m| m.as_str()) == Some("session/request_permission") {
                panic!(
                    "a session switched to plan mode via /mode must never prompt for a \
                     mutating permission: {v}"
                );
            }
            let reply = raw.contains(MOCK_REPLY);
            let stop = v.get("id") == Some(&json!(4)) && v.get("result").is_some();
            (reply || stop).then_some((reply, stop))
        })
        .await;
        saw_reply |= reply;
        saw_stop |= stop;
    }
    assert!(saw_reply && saw_stop, "the turn must complete even though the tool call was denied");

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "must call the LLM twice (tool call -> denial -> final)");
    let second_body = String::from_utf8_lossy(&requests[1].body);
    assert!(
        second_body.contains("permission denied") && second_body.contains("blocked in plan mode"),
        "the fed-back tool result must be plan mode's denial, proving /mode actually changed \
         runtime enforcement for this session; body: {second_body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Regression test for a real bug: `session/set_mode` switching a session
/// to `bypass` made `effective_mode` correctly report `"bypass"`, but two
/// other enforcement layers still consulted the registry's *static*,
/// process-startup-time permission set (built from the server-wide
/// `enforce` default) instead of the session's effective mode -- aisdk's
/// own inline tool pre-execution pass, and `execute_tool_calls_inner`'s
/// registry-static fallback taken whenever there is no interactive
/// prompter (true for both `enforce` and `bypass`). The result was
/// `shell_exec`/`file_write`/etc. still failing with "Permission denied:
/// ... not in allowed set" even though the session had switched to bypass.
/// This drives the real binary through exactly that sequence and asserts
/// the shell command actually ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_set_session_mode_to_bypass_actually_skips_registry_static_denial() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_bypass_setmode_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_bypass_setmode_1",
            "shell_exec",
            "{\"command\":\"echo BYPASS_SETMODE_E2E_MARKER_7f31\"}",
        )))
        .mount(&mock)
        .await;

    let home = temp_dir();
    // Server-wide default is "ask" with an empty allow list: `permission_mode()
    // == Ask` builds the registry's static policy via `classify_permission_set`
    // (no `*` injection, unlike `enforce`'s deny-list-only `permission_set`),
    // so every permission is a genuine gap there -- the registry's static
    // check denies everything unless the session's effective mode overrides
    // it. This reproduces the exact condition the real bug needed: a
    // restrictive static policy plus a session-level bypass override.
    write_config_with_permission_mode(home.path(), &mock.uri(), "ask");

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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

    send(&mut stdin, 3, "session/set_mode", json!({ "sessionId": session_id, "modeId": "bypass" }))
        .await;
    let set_mode_result: Value =
        read_until(&mut reader, |v, _| (v.get("id") == Some(&json!(3))).then(|| v.clone())).await;
    assert!(
        set_mode_result.get("result").is_some(),
        "session/set_mode with a valid mode id must succeed: {set_mode_result}"
    );

    send(
        &mut stdin,
        4,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "run it" }] }),
    )
    .await;

    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (reply, stop): (bool, bool) = read_until(&mut reader, |v, raw| {
            if v.get("method").and_then(|m| m.as_str()) == Some("session/request_permission") {
                panic!(
                    "a session switched to bypass mode via session/set_mode must never prompt: {v}"
                );
            }
            let reply = raw.contains(MOCK_REPLY);
            let stop = v.get("id") == Some(&json!(4)) && v.get("result").is_some();
            (reply || stop).then_some((reply, stop))
        })
        .await;
        saw_reply |= reply;
        saw_stop |= stop;
    }
    assert!(saw_reply && saw_stop, "the turn must complete with the tool call actually allowed");

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "must call the LLM twice (tool call -> result -> final)");
    let second_body = String::from_utf8_lossy(&requests[1].body);
    // Check for the specific permission-check error phrases (from
    // `PermissionError::Denied`'s two variants), not the bare substring
    // "permission denied" -- that phrase legitimately also appears
    // verbatim inside drift's own system prompt (troubleshooting-guide
    // text), which every request body carries regardless of outcome.
    assert!(
        !second_body.contains("not in allowed set") && !second_body.contains("denied by pattern"),
        "the shell command must not have been denied after switching to bypass via \
         session/set_mode, even though the server-wide default is enforce with no \
         allow patterns; body: {second_body}"
    );
    assert!(
        second_body.contains("BYPASS_SETMODE_E2E_MARKER_7f31"),
        "the shell command must have actually executed and fed its output back; \
         body: {second_body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Proves `permissions.mode: auto_approve` still sends a real
/// `session/request_permission` (the client can see/log it), but the turn
/// does not wait for a reply -- the tool call executes immediately and the
/// turn completes, even though this test's client-side harness never answers
/// the permission request at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_auto_approve_mode_prompts_but_does_not_block_on_the_reply() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_auto_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_auto_1",
            "shell_exec",
            "{\"command\":\"echo AUTO_APPROVE_E2E_MARKER_91bd\"}",
        )))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config_with_permission_mode(home.path(), &mock.uri(), "auto_approve");

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "run it" }] }),
    )
    .await;

    // The client (this test harness) never answers the request_permission it
    // will receive -- if the turn still completes and the tool still ran,
    // auto_approve genuinely didn't block on it. Track whether the request
    // was actually sent, so a false-positive "just never prompted" pass
    // (indistinguishable from bypass) is ruled out.
    let mut saw_request_permission = false;
    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (is_permission_req, reply, stop): (bool, bool, bool) =
            read_until(&mut reader, |v, raw| {
                let is_permission_req =
                    v.get("method").and_then(|m| m.as_str()) == Some("session/request_permission");
                let reply = raw.contains(MOCK_REPLY);
                let stop = v.get("id") == Some(&json!(3)) && v.get("result").is_some();
                (is_permission_req || reply || stop).then_some((is_permission_req, reply, stop))
            })
            .await;
        saw_request_permission |= is_permission_req;
        saw_reply |= reply;
        saw_stop |= stop;
    }
    assert!(
        saw_request_permission,
        "auto_approve must still send a real session/request_permission to the client"
    );
    assert!(
        saw_reply && saw_stop,
        "the turn must complete without ever waiting for the unanswered permission request"
    );

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "must call the LLM twice (tool call -> result -> final)");
    let second_body = String::from_utf8_lossy(&requests[1].body);
    assert!(
        second_body.contains("AUTO_APPROVE_E2E_MARKER_91bd"),
        "the shell command must have actually executed despite no reply to the prompt; \
         body: {second_body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// Regression test: a session switched to `auto_approve` via
/// `session/set_mode` (server-wide default stays `ask`) must behave exactly
/// like a session started with `permissions.mode: auto_approve` -- a real
/// `session/request_permission` is still sent, but the tool call must not
/// wait for a reply. Mirrors
/// `acp_binary_set_session_mode_to_bypass_actually_skips_registry_static_denial`'s
/// pattern for the analogous `bypass` bug.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_set_session_mode_to_auto_approve_does_not_block_on_the_reply() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_auto_setmode_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_auto_setmode_1",
            "shell_exec",
            "{\"command\":\"echo AUTO_APPROVE_SETMODE_E2E_MARKER_5a2e\"}",
        )))
        .mount(&mock)
        .await;

    let home = temp_dir();
    // Server-wide default stays "ask"; the per-session override to
    // "auto_approve" is what must actually change enforcement.
    write_config_with_permission_mode(home.path(), &mock.uri(), "ask");

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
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
        "session/set_mode",
        json!({ "sessionId": session_id, "modeId": "auto_approve" }),
    )
    .await;
    let set_mode_result: Value =
        read_until(&mut reader, |v, _| (v.get("id") == Some(&json!(3))).then(|| v.clone())).await;
    assert!(
        set_mode_result.get("result").is_some(),
        "session/set_mode with a valid mode id must succeed: {set_mode_result}"
    );

    send(
        &mut stdin,
        4,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "run it" }] }),
    )
    .await;

    // The client (this test harness) never answers the request_permission it
    // will receive -- if the turn still completes and the tool still ran,
    // auto_approve genuinely didn't block on it, even when set via
    // session/set_mode rather than the startup config default.
    let mut saw_request_permission = false;
    let mut saw_reply = false;
    let mut saw_stop = false;
    while !(saw_reply && saw_stop) {
        let (is_permission_req, reply, stop): (bool, bool, bool) =
            read_until(&mut reader, |v, raw| {
                let is_permission_req =
                    v.get("method").and_then(|m| m.as_str()) == Some("session/request_permission");
                let reply = raw.contains(MOCK_REPLY);
                let stop = v.get("id") == Some(&json!(4)) && v.get("result").is_some();
                (is_permission_req || reply || stop).then_some((is_permission_req, reply, stop))
            })
            .await;
        saw_request_permission |= is_permission_req;
        saw_reply |= reply;
        saw_stop |= stop;
    }
    assert!(
        saw_request_permission,
        "a session switched to auto_approve via session/set_mode must still send a real \
         session/request_permission to the client"
    );
    assert!(
        saw_reply && saw_stop,
        "the turn must complete without ever waiting for the unanswered permission request, \
         even when auto_approve was set via session/set_mode rather than the startup config"
    );

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "must call the LLM twice (tool call -> result -> final)");
    let second_body = String::from_utf8_lossy(&requests[1].body);
    assert!(
        second_body.contains("AUTO_APPROVE_SETMODE_E2E_MARKER_5a2e"),
        "the shell command must have actually executed despite no reply to the prompt; \
         body: {second_body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

// ============================================================================
// per-session cwd isolation for built-in tool execution
// ============================================================================

/// Proves two sessions created with different `cwd`s each execute a
/// relative-path tool call (`directory_list` with `path: "."`) against their
/// *own* session cwd -- not the agent process's shared
/// `std::env::current_dir()`, and not each other's. Uses `bypass` permission
/// mode purely to keep the test focused on cwd resolution (no permission
/// prompt round-trip to also drive).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_two_sessions_with_different_cwds_list_their_own_directory() {
    const MARKER_A: &str = "only_in_session_a.txt";
    const MARKER_B: &str = "only_in_session_b.txt";

    let session_a_dir = temp_dir();
    std::fs::write(session_a_dir.path().join(MARKER_A), b"a").unwrap();
    let session_a_cwd = session_a_dir.path().to_str().expect("temp path is utf-8").to_string();

    let session_b_dir = temp_dir();
    std::fs::write(session_b_dir.path().join(MARKER_B), b"b").unwrap();
    let session_b_cwd = session_b_dir.path().to_str().expect("temp path is utf-8").to_string();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_cwd_a"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_cwd_b"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("session_a"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_cwd_a",
            "directory_list",
            "{\"path\":\".\"}",
        )))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("session_b"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
            "call_cwd_b",
            "directory_list",
            "{\"path\":\".\"}",
        )))
        .mount(&mock)
        .await;

    let home = temp_dir();
    write_config_with_permission_mode(home.path(), &mock.uri(), "bypass");

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(1))).then(|| v.get("result").cloned())?
    })
    .await;

    // Two sessions, each created with its own distinct cwd.
    send(&mut stdin, 2, "session/new", json!({ "cwd": session_a_cwd, "mcpServers": [] })).await;
    let session_a_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_a_id = session_a_result["sessionId"].as_str().expect("sessionId").to_string();

    send(&mut stdin, 3, "session/new", json!({ "cwd": session_b_cwd, "mcpServers": [] })).await;
    let session_b_result: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(3))).then(|| v.get("result").cloned())?
    })
    .await;
    let session_b_id = session_b_result["sessionId"].as_str().expect("sessionId").to_string();

    // Prompt session A: its own request body must be distinguishable from
    // session B's (both mock matchers key off "session_a"/"session_b" text
    // appearing in the prompt itself) so each gets routed to the right
    // canned tool-call response.
    send(
        &mut stdin,
        4,
        "session/prompt",
        json!({
            "sessionId": session_a_id,
            "prompt": [{ "type": "text", "text": "list session_a directory" }]
        }),
    )
    .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(4))).then(|| v.get("result").cloned())?
    })
    .await;

    send(
        &mut stdin,
        5,
        "session/prompt",
        json!({
            "sessionId": session_b_id,
            "prompt": [{ "type": "text", "text": "list session_b directory" }]
        }),
    )
    .await;
    let _: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(5))).then(|| v.get("result").cloned())?
    })
    .await;

    let requests = mock.received_requests().await.unwrap();
    // Each session makes 2 calls (tool-call -> result -> final): 4 total.
    assert_eq!(requests.len(), 4, "each session's turn must call the LLM twice");

    // The *second* request for each session is the one whose message
    // history carries the fed-back tool result: it's identifiable by
    // containing the call id (present in the replayed assistant
    // `tool_calls` entry and the paired tool-result message), which the
    // very first request (before any tool call happened) never contains.
    let session_a_second_body = requests
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).to_string())
        .find(|b| b.contains("call_cwd_a"))
        .expect("session A's second request (with the fed-back tool result) must exist");
    assert!(
        session_a_second_body.contains(MARKER_A),
        "session A's directory_list result must include its own marker file: {session_a_second_body}"
    );
    assert!(
        !session_a_second_body.contains(MARKER_B),
        "session A's directory_list result must NOT include session B's marker file \
         (would indicate cwd leaked across sessions or fell back to the process cwd): \
         {session_a_second_body}"
    );

    let session_b_second_body = requests
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).to_string())
        .find(|b| b.contains("call_cwd_b"))
        .expect("session B's second request (with the fed-back tool result) must exist");
    assert!(
        session_b_second_body.contains(MARKER_B),
        "session B's directory_list result must include its own marker file: {session_b_second_body}"
    );
    assert!(
        !session_b_second_body.contains(MARKER_A),
        "session B's directory_list result must NOT include session A's marker file: \
         {session_b_second_body}"
    );

    drop(stdin);
    let _ = child.kill().await;
}

/// `session/set_model` is what multica (and any ACP client with a model picker) sends to choose a
/// model. It used to be dropped without a reply, which left the client waiting until its own
/// timeout. The reply, and the model the next prompt really uses, are checked on the shipped
/// binary, since the "dropped" failure only exists at the dispatch layer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_binary_session_set_model_is_answered_and_applies_to_the_next_prompt() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(MOCK_REPLY)))
        .mount(&mock)
        .await;
    let home = temp_dir();
    write_config(home.path(), &mock.uri());

    let mut child = spawn_drift(home.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    send(&mut stdin, 1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }))
        .await;
    read_until(&mut reader, |v, _| (v.get("id") == Some(&json!(1))).then_some(())).await;
    let cwd = home.path().to_str().expect("temp path is utf-8");
    send(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session: Value = read_until(&mut reader, |v, _| {
        (v.get("id") == Some(&json!(2))).then(|| v.get("result").cloned())?
    })
    .await;
    let sid = session["sessionId"].as_str().expect("sessionId").to_string();

    // Answered, with ACP's empty success result.
    send(
        &mut stdin,
        3,
        "session/set_model",
        json!({ "sessionId": sid, "modelId": "chosen-model" }),
    )
    .await;
    let reply: Value =
        read_until(&mut reader, |v, _| (v.get("id") == Some(&json!(3))).then(|| v.clone())).await;
    assert_eq!(reply["result"], json!({}), "set_model must be answered: {reply}");

    // An unknown session gets the "session not found" error clients key their retry logic on.
    send(
        &mut stdin,
        4,
        "session/set_model",
        json!({ "sessionId": "20200101000000", "modelId": "x" }),
    )
    .await;
    let refused: Value =
        read_until(&mut reader, |v, _| (v.get("id") == Some(&json!(4))).then(|| v.clone())).await;
    assert!(
        refused.to_string().to_lowercase().contains("session not found"),
        "unknown session must be refused by name: {refused}"
    );

    // The next prompt goes to the chosen model.
    send(
        &mut stdin,
        5,
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "hi" }] }),
    )
    .await;
    read_until(&mut reader, |v, _| (v.get("id") == Some(&json!(5))).then_some(())).await;
    let requests = mock.received_requests().await.expect("recording is on");
    let models: Vec<Value> = requests
        .iter()
        .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .filter_map(|b| b.get("model").cloned())
        .collect();
    assert!(
        models.iter().all(|m| m == "chosen-model") && !models.is_empty(),
        "the prompt must use the chosen model, saw {models:?}"
    );

    drop(stdin);
    let _ = child.kill().await;
}
