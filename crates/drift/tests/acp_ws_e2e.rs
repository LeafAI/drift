//! Binary-level end-to-end test for the Drift ACP server's WebSocket
//! transport, proving genuine multi-client fan-out: two independent WS
//! connections attached to the *same* session both receive a background
//! task's live notification, not just whichever connection last prompted.
//!
//! Unlike `acp_e2e.rs` (stdio transport, one client per process), this
//! spawns `drift acp --listen <addr>` once and opens two real WebSocket
//! connections against it with `tokio-tungstenite`, exercising the exact
//! transport `crates/drift/src/acp_ws.rs` implements and the
//! `ConnectionRegistry` fan-out logic in `acp_server.rs`.

use std::process::Stdio;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const READ_TIMEOUT: Duration = Duration::from_secs(20);

/// Hands out a port that is unique within this process and below the OS
/// ephemeral range, WITHOUT ever holding a listening socket.
///
/// Probing by binding a listener (port 0 or otherwise) and dropping it is
/// racy: on macOS `std` creates the socket and marks it close-on-exec in two
/// steps, so a parallel test that spawns a `drift` child in between hands the
/// child a copy of the probe socket. The child then keeps the port in LISTEN
/// after the probe is dropped, and the server meant to use it fails to bind
/// with EADDRINUSE. A refused connect needs no listener and leaks nothing.
async fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    const LOW: u16 = 10_000;
    const SPAN: u16 = 20_000;
    static NEXT: AtomicU16 = AtomicU16::new(0);
    loop {
        let step = NEXT.fetch_add(1, Ordering::Relaxed);
        let offset = (std::process::id() as u16).wrapping_mul(97).wrapping_add(step) % SPAN;
        let port = LOW + offset;
        if TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            return port;
        }
    }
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

fn chat_completion_body(content: &str) -> Value {
    json!({
        "id": "chatcmpl-e2e",
        "object": "chat.completion",
        "created": 0,
        "model": "gpt-4o-mini",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": content, "tool_calls": null },
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
    })
}

fn spawn_drift_ws(home: &std::path::Path, addr: &str) -> Child {
    spawn_drift_ws_with_stdio(home, addr, Stdio::null(), Stdio::null())
}

/// Like [`spawn_drift_ws`], but lets the caller supply its own stdin/stdout
/// handles -- used by the dual-transport test, which drives the *same*
/// process over stdio JSON-RPC lines as well as WebSocket frames, so it
/// needs piped (not null) stdio.
fn spawn_drift_ws_with_stdio(
    home: &std::path::Path,
    addr: &str,
    stdin: Stdio,
    stdout: Stdio,
) -> Child {
    spawn_drift_ws_with_stdio_and_env(home, addr, stdin, stdout, &[])
}

/// Spawns `drift acp --listen <addr>` with `DRIFT_WS_FAST_KEEPALIVE` set,
/// switching the server's WebSocket keepalive to
/// `KeepaliveConfig::for_testing()`'s 100ms ping / 400ms idle-timeout
/// schedule -- used by the keepalive e2e tests below, which need to
/// actually observe ping delivery and idle-timeout closure without waiting
/// on the real 30s/90s production schedule.
fn spawn_drift_ws_with_fast_keepalive(home: &std::path::Path, addr: &str) -> Child {
    spawn_drift_ws_with_stdio_and_env(
        home,
        addr,
        Stdio::null(),
        Stdio::null(),
        &[("DRIFT_WS_FAST_KEEPALIVE", "1")],
    )
}

fn spawn_drift_ws_with_stdio_and_env(
    home: &std::path::Path,
    addr: &str,
    stdin: Stdio,
    stdout: Stdio,
    extra_env: &[(&str, &str)],
) -> Child {
    let log_path = home.join("drift-stderr.log");
    let log_file = std::fs::File::create(&log_path).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_drift"));
    cmd.args([
        "--log-level",
        "debug",
        "acp",
        "--no-session-persistence",
        "--loop",
        "__e2e_none__",
        "--listen",
        addr,
    ])
    .env("HOME", home)
    .env("USERPROFILE", home)
    .stdin(stdin)
    .stdout(stdout)
    .stderr(Stdio::from(log_file))
    .kill_on_drop(true);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.spawn().expect("spawn drift binary with --listen")
}

/// Polls `GET /status` until the WS server is accepting connections, or
/// panics after a generous timeout -- the spawned process needs a moment
/// to bind its listener after starting.
async fn wait_for_ws_server(addr: &str) {
    let url = format!("http://{addr}/status");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if reqwest::get(&url).await.is_ok() {
            return;
        }
        if std::time::Instant::now() > deadline {
            panic!("drift --listen server never came up at {addr}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_ws(addr: &str) -> WsStream {
    let url = format!("ws://{addr}/acp");
    let (ws, _) = timeout(READ_TIMEOUT, tokio_tungstenite::connect_async(&url))
        .await
        .expect("WS connect timed out")
        .expect("WS connect failed");
    ws
}

async fn send_json(ws: &mut WsStream, value: &Value) {
    let line = serde_json::to_string(value).unwrap();
    ws.send(Message::text(line)).await.expect("WS send failed");
}

/// Reads WS text frames from `ws` until `pred` returns `Some`, skipping
/// anything that doesn't parse as JSON. Fails on timeout/close.
async fn read_until<F, R>(ws: &mut WsStream, mut pred: F) -> R
where
    F: FnMut(&Value) -> Option<R>,
{
    timeout(READ_TIMEOUT, async {
        loop {
            let msg = ws.next().await.expect("WS stream ended unexpectedly").expect("WS error");
            if let Message::Text(text) = msg
                && let Ok(v) = serde_json::from_str::<Value>(&text)
                && let Some(found) = pred(&v)
            {
                return found;
            }
        }
    })
    .await
    .expect("timed out waiting for expected WS message")
}

/// Drains whatever text frames are *immediately* available on `ws` without
/// blocking further, using a short per-message timeout so the absence of
/// more output ends the drain rather than hanging.
async fn drain_available(ws: &mut WsStream) -> Vec<Value> {
    let mut out = Vec::new();
    loop {
        match timeout(Duration::from_millis(300), ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    out.push(v);
                }
            }
            Ok(Some(Ok(_))) => continue,
            _ => break,
        }
    }
    out
}

/// Extracts the text of an `AgentThoughtChunk`/`AgentMessageChunk`
/// `session/update` notification's content block, if `v` is one.
fn extract_chunk_text(v: &Value) -> Option<String> {
    if v.get("method").and_then(|m| m.as_str()) != Some("session/update") {
        return None;
    }
    let update = v.get("params")?.get("update")?;
    let content = update.get("content")?;
    content.get("text").and_then(|t| t.as_str()).map(|s| s.to_string())
}

/// Proves two independent WebSocket connections attached to the same
/// session both receive a background task's completion notification: a
/// `web_crawl` tool call started over connection A must push its
/// `AgentThoughtChunk` completion notice to connection B too, not just A --
/// this is the actual behavior `ConnectionRegistry::fanout` exists for
/// (previously, a second connection prompting the same session would
/// silently overwrite the first's registry entry, and only the most
/// recently prompting connection would ever be notified).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_background_task_notification_fans_out_to_every_attached_connection() {
    let crawl_target = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html><body>hi</body></html>"))
        .mount(&crawl_target)
        .await;
    let crawl_dest = TempDir::new().unwrap();

    let llm_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
                "call_crawl",
                "web_crawl",
                &json!({
                    "url": crawl_target.uri(),
                    "destination": crawl_dest.path().to_str().unwrap(),
                    "max_depth": 0,
                    "max_pages": 1
                })
                .to_string(),
            )),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&llm_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body("done")))
        .with_priority(2)
        .mount(&llm_mock)
        .await;

    let home = TempDir::new().unwrap();
    write_config(home.path(), &llm_mock.uri());

    let port = free_port().await;
    let addr = format!("127.0.0.1:{port}");
    let mut child = spawn_drift_ws(home.path(), &addr);
    wait_for_ws_server(&addr).await;

    // Connection A: creates the session and triggers the delegate... er,
    // web_crawl tool call.
    let mut ws_a = connect_ws(&addr).await;
    send_json(
        &mut ws_a,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                 "params": { "protocolVersion": 1, "clientCapabilities": {} } }),
    )
    .await;
    read_until(&mut ws_a, |v| (v.get("id") == Some(&json!(1))).then_some(())).await;

    let cwd = home.path().to_str().unwrap().to_string();
    send_json(
        &mut ws_a,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new",
                 "params": { "cwd": cwd, "mcpServers": [] } }),
    )
    .await;
    let session_id: String = read_until(&mut ws_a, |v| {
        (v.get("id") == Some(&json!(2)))
            .then(|| v["result"]["sessionId"].as_str().map(|s| s.to_string()))?
    })
    .await;

    // Connection B: a second, independent client attaching to the *same*
    // session id -- e.g. a second IDE window, or a monitoring tool. Under
    // stdio this scenario is impossible (one process, one client); under
    // WS it's exactly the case `ConnectionRegistry` must support. B
    // attaches here by sending its own idle prompt (a plain slash command
    // that ends the turn immediately with no LLM call), which registers
    // B's connection in `ConnectionRegistry` for this session id, alongside
    // (not instead of) A's. See
    // `ws_load_only_client_still_receives_live_notifications_from_another_connection`
    // below for the equivalent proof when B attaches via `session/load`
    // instead, never sending a prompt of its own.
    let mut ws_b = connect_ws(&addr).await;
    send_json(
        &mut ws_b,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                 "params": { "protocolVersion": 1, "clientCapabilities": {} } }),
    )
    .await;
    read_until(&mut ws_b, |v| (v.get("id") == Some(&json!(1))).then_some(())).await;
    send_json(
        &mut ws_b,
        &json!({ "jsonrpc": "2.0", "id": 10, "method": "session/prompt",
                 "params": { "sessionId": session_id,
                              "prompt": [{ "type": "text", "text": "/metadata" }] } }),
    )
    .await;
    read_until(&mut ws_b, |v| (v.get("id") == Some(&json!(10))).then_some(())).await;
    // Draining /metadata's own reply notification so it isn't mistaken for
    // the web_crawl completion notice below.
    drain_available(&mut ws_b).await;

    // Now drive the actual turn over connection A: this triggers the
    // `web_crawl` tool call, which starts a *background* task -- its
    // completion notification is what must fan out to B.
    //
    // Deliberately do NOT wait for the `session/prompt` (id: 3) response
    // here before searching for the completion notice below: the
    // background task can finish (and its notification be sent) *before*
    // the enclosing turn's own JSON-RPC response goes out (the log shows
    // both orderings happen depending on scheduling). A `read_until` that
    // waits specifically for id 3 would silently discard every frame it
    // skips past on the way there, including the completion notice itself
    // if it happens to arrive first -- so the completion notice must be
    // searched for from a single continuous read starting right after the
    // prompt is sent, not after an intermediate discarding wait.
    send_json(
        &mut ws_a,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
                 "params": { "sessionId": session_id,
                              "prompt": [{ "type": "text", "text": "crawl the site" }] } }),
    )
    .await;

    // Poll both connections for the completion notice, tolerating other
    // unrelated frames (e.g. the turn's own id:3 response, session/update
    // echoes) in between. Checking both, not just B, is the actual
    // fan-out proof: a regression back to "pick one connection" would
    // still happen to satisfy a B-only assertion whenever B's own entry
    // happens to be the one picked (an ordering accident, not a
    // guarantee) -- requiring *both* to receive it is only satisfiable by
    // genuine fan-out to every attached connection.
    let a_result = timeout(READ_TIMEOUT, async {
        loop {
            let msg = ws_a.next().await;
            let Some(Ok(Message::Text(text))) = msg else { continue };
            if let Ok(v) = serde_json::from_str::<Value>(&text)
                && let Some(t) = extract_chunk_text(&v).filter(|t| t.contains("web_crawl"))
            {
                break t;
            }
        }
    })
    .await;
    if a_result.is_err() {
        let _ = child.kill().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        eprintln!(
            "DEBUG: A timed out; server log:\n{}",
            std::fs::read_to_string(home.path().join(".drift").join("drift.log"))
                .unwrap_or_default()
        );
    }
    let a_notice = a_result.expect("timed out waiting on A");
    let b_notice =
        read_until(&mut ws_b, |v| extract_chunk_text(v).filter(|t| t.contains("web_crawl"))).await;
    for (label, notice) in [("A", &a_notice), ("B", &b_notice)] {
        assert!(
            notice.contains("finished")
                || notice.contains("cancelled")
                || notice.contains("failed"),
            "connection {label} must receive the web_crawl completion notice: got {notice:?}"
        );
    }

    let _ = child.kill().await;
}

/// Writes a single JSON-RPC request as one newline-terminated line on the
/// stdio transport (mirrors `acp_e2e.rs`'s own `send` helper).
async fn send_stdio(stdin: &mut ChildStdin, id: i64, method: &str, params: Value) {
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    let mut line = serde_json::to_string(&req).unwrap();
    line.push('\n');
    stdin.write_all(line.as_bytes()).await.expect("write stdio request");
    stdin.flush().await.expect("flush stdio request");
}

/// Reads stdout lines until `pred` returns `Some`, skipping non-JSON noise.
/// Fails on timeout/EOF (mirrors `acp_e2e.rs`'s own `read_until`).
async fn read_until_stdio<R, F>(reader: &mut BufReader<ChildStdout>, mut pred: F) -> R
where
    F: FnMut(&Value) -> Option<R>,
{
    timeout(READ_TIMEOUT, async {
        let mut buf = String::new();
        loop {
            buf.clear();
            let n = reader.read_line(&mut buf).await.expect("read stdio line");
            if n == 0 {
                panic!("ACP server closed stdout before producing the expected message");
            }
            if let Ok(v) = serde_json::from_str::<Value>(buf.trim_end())
                && let Some(found) = pred(&v)
            {
                return found;
            }
        }
    })
    .await
    .expect("timed out waiting for expected stdout message")
}

/// Proves `--listen` is additive, not exclusive: a single `drift acp
/// --listen <addr>` process serves stdio *and* WebSocket at the same time,
/// and a session created over one transport is fully usable (in particular,
/// its background-task completion notices fan out) from a client attached
/// over the *other* transport. This is the actual behavior `AcpServer::run`/
/// `run_ws` taking `&self` (instead of consuming `self`) exists to enable --
/// a regression back to the old "one or the other" `match` in `main.rs`
/// would make this test hang waiting for either the stdio or the WS
/// handshake, whichever transport the regressed build dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listen_is_additive_stdio_and_websocket_serve_the_same_session_together() {
    let crawl_target = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html><body>hi</body></html>"))
        .mount(&crawl_target)
        .await;
    let crawl_dest = TempDir::new().unwrap();

    let llm_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(tool_call_completion_body(
                "call_crawl",
                "web_crawl",
                &serde_json::to_string(&json!({
                    "url": crawl_target.uri(),
                    "destination": crawl_dest.path().to_str().unwrap(),
                    "max_depth": 0,
                    "max_pages": 1,
                }))
                .unwrap(),
            )),
        )
        .with_priority(1)
        .mount(&llm_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body("done")))
        .with_priority(2)
        .mount(&llm_mock)
        .await;

    let home = TempDir::new().unwrap();
    write_config(home.path(), &llm_mock.uri());

    let port = free_port().await;
    let addr = format!("127.0.0.1:{port}");
    let mut child = spawn_drift_ws_with_stdio(home.path(), &addr, Stdio::piped(), Stdio::piped());
    wait_for_ws_server(&addr).await;

    // Drive the stdio transport: create the session here.
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("child stdout"));
    send_stdio(
        &mut stdin,
        1,
        "initialize",
        json!({ "protocolVersion": 1, "clientCapabilities": {} }),
    )
    .await;
    read_until_stdio(&mut stdout, |v| (v.get("id") == Some(&json!(1))).then_some(())).await;

    let cwd = home.path().to_str().unwrap().to_string();
    send_stdio(&mut stdin, 2, "session/new", json!({ "cwd": cwd, "mcpServers": [] })).await;
    let session_id: String = read_until_stdio(&mut stdout, |v| {
        (v.get("id") == Some(&json!(2)))
            .then(|| v["result"]["sessionId"].as_str().map(|s| s.to_string()))?
    })
    .await;

    // Attach a second client to the *same* session over WebSocket -- the
    // other transport, same process, same session id.
    let mut ws = connect_ws(&addr).await;
    send_json(
        &mut ws,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                 "params": { "protocolVersion": 1, "clientCapabilities": {} } }),
    )
    .await;
    read_until(&mut ws, |v| (v.get("id") == Some(&json!(1))).then_some(())).await;
    send_json(
        &mut ws,
        &json!({ "jsonrpc": "2.0", "id": 10, "method": "session/prompt",
                 "params": { "sessionId": session_id,
                              "prompt": [{ "type": "text", "text": "/metadata" }] } }),
    )
    .await;
    read_until(&mut ws, |v| (v.get("id") == Some(&json!(10))).then_some(())).await;
    drain_available(&mut ws).await;

    // Drive the actual turn over stdio: triggers the background `web_crawl`
    // task. Its completion notice must fan out to the WS connection too,
    // proving the session (and its `ConnectionRegistry` entries) are truly
    // shared across both transports within this one process.
    send_stdio(
        &mut stdin,
        3,
        "session/prompt",
        json!({ "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "crawl the site" }] }),
    )
    .await;

    let ws_notice =
        read_until(&mut ws, |v| extract_chunk_text(v).filter(|t| t.contains("web_crawl"))).await;
    assert!(
        ws_notice.contains("finished") || ws_notice.contains("failed"),
        "the WS-attached connection must receive the web_crawl completion notice raised by a \
         stdio-driven turn on the same session: got {ws_notice:?}"
    );

    let _ = child.kill().await;
}

/// Proves the `session/load`/`session/resume` fan-out registration fix:
/// a WebSocket connection that attaches to an existing session purely by
/// `session/load` -- never sending a `session/prompt` of its own -- still
/// receives another connection's live turn notifications, not just the
/// one-time history replay `session/load` performs at attach time.
///
/// This is exactly the real-world shape that exposed the gap: a client
/// (e.g. a monitoring/mirroring tool) attaches read-only to watch a
/// session another client is actively driving. Before this fix,
/// `ConnectionRegistry` was only ever populated inside
/// `handle_prompt_request`, so a load-only connection was invisible to
/// live fan-out -- it would see the replayed history and then nothing
/// ever again, regardless of how much real activity followed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_load_only_client_still_receives_live_notifications_from_another_connection() {
    let llm_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(chat_completion_body("LOAD_ONLY_FANOUT_MARKER")),
        )
        .mount(&llm_mock)
        .await;

    let home = TempDir::new().unwrap();
    write_config(home.path(), &llm_mock.uri());

    let port = free_port().await;
    let addr = format!("127.0.0.1:{port}");
    let mut child = spawn_drift_ws(home.path(), &addr);
    wait_for_ws_server(&addr).await;

    // Connection A: creates the session (but does not yet prompt it).
    let mut ws_a = connect_ws(&addr).await;
    send_json(
        &mut ws_a,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                 "params": { "protocolVersion": 1, "clientCapabilities": {} } }),
    )
    .await;
    read_until(&mut ws_a, |v| (v.get("id") == Some(&json!(1))).then_some(())).await;

    let cwd = home.path().to_str().unwrap().to_string();
    send_json(
        &mut ws_a,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new",
                 "params": { "cwd": cwd, "mcpServers": [] } }),
    )
    .await;
    let session_id: String = read_until(&mut ws_a, |v| {
        (v.get("id") == Some(&json!(2)))
            .then(|| v["result"]["sessionId"].as_str().map(|s| s.to_string()))?
    })
    .await;

    // Connection B: attaches via `session/load` ONLY -- it never sends a
    // `session/prompt` of its own. This is the exact shape that must now
    // register for fan-out.
    let mut ws_b = connect_ws(&addr).await;
    send_json(
        &mut ws_b,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                 "params": { "protocolVersion": 1, "clientCapabilities": {} } }),
    )
    .await;
    read_until(&mut ws_b, |v| (v.get("id") == Some(&json!(1))).then_some(())).await;
    send_json(
        &mut ws_b,
        &json!({ "jsonrpc": "2.0", "id": 20, "method": "session/load",
                 "params": { "sessionId": session_id, "cwd": cwd, "mcpServers": [] } }),
    )
    .await;
    read_until(&mut ws_b, |v| (v.get("id") == Some(&json!(20))).then_some(())).await;
    // Drain whatever the (empty) history replay produced so it isn't
    // mistaken for the live notice asserted on below.
    drain_available(&mut ws_b).await;

    // Drive the actual turn over connection A. B never prompted -- if the
    // fan-out fix regressed, B would see nothing at all here and the test
    // would time out.
    send_json(
        &mut ws_a,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
                 "params": { "sessionId": session_id,
                              "prompt": [{ "type": "text", "text": "hello" }] } }),
    )
    .await;

    let b_notice = read_until(&mut ws_b, |v| {
        extract_chunk_text(v).filter(|t| t.contains("LOAD_ONLY_FANOUT_MARKER"))
    })
    .await;
    assert!(
        b_notice.contains("LOAD_ONLY_FANOUT_MARKER"),
        "a session/load-only connection must still receive live notifications from another \
         connection's turn: got {b_notice:?}"
    );

    let _ = child.kill().await;
}

// Attachment is a live subscription, not a history or session lifecycle operation.
async fn session_rpc(ws: &mut WsStream, id: i64, method: &str, params: Value) -> Value {
    send_json(ws, &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).await;
    read_until(ws, |v| (v.get("id") == Some(&json!(id))).then(|| v.clone())).await
}

const ATTACH: &str = "_cc.leafai/session/attach";
const DETACH: &str = "_cc.leafai/session/detach";

fn session_entry<'a>(response: &'a Value, id: &str) -> &'a Value {
    response["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["sessionId"].as_str() == Some(id))
        .expect("session present")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_live_session_attachment_is_scoped_and_never_restores_or_replays() {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(1500))
                .set_body_json(chat_completion_body("ATTACH_FANOUT_MARKER")),
        )
        .mount(&llm)
        .await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &llm.uri());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["acp", "--loop", "__e2e_none__", "--listen", &addr])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_for_ws_server(&addr).await;
    let mut a = connect_ws(&addr).await;
    let mut b = connect_ws(&addr).await;
    let init = json!({"protocolVersion":1,"clientCapabilities":{}});
    let response = session_rpc(&mut a, 1, "initialize", init.clone()).await;
    let cap = &response["result"]["agentCapabilities"]["_meta"]["cc.leafai/sessionAttachment"];
    assert_eq!(cap["version"], 1);
    assert_eq!(cap["attach"], ATTACH);
    assert_eq!(cap["detach"], DETACH);
    session_rpc(&mut b, 1, "initialize", init).await;
    let cwd = home.path().to_str().unwrap();
    let sid = session_rpc(&mut a, 2, "session/new", json!({"cwd":cwd,"mcpServers":[]})).await
        ["result"]["sessionId"].as_str().unwrap().to_string();
    let other = session_rpc(&mut a, 3, "session/new", json!({"cwd":cwd,"mcpServers":[]})).await
        ["result"]["sessionId"].as_str().unwrap().to_string();
    let list = session_rpc(&mut b, 2, "session/list", json!({})).await;
    assert_eq!(session_entry(&list, &sid)["_meta"]["active"], true);
    assert_eq!(session_entry(&list, &sid)["_meta"]["connectionCount"], 1);
    assert_eq!(session_entry(&list, &sid)["_meta"]["running"], false);

    let unknown = "unknown-attachment-test";
    for (i, method) in [ATTACH, DETACH, "session/resume"].into_iter().enumerate() {
        let response = session_rpc(
            &mut b,
            10 + i as i64,
            method,
            json!({"sessionId":unknown,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
        assert!(response.get("error").is_some(), "{response}");
    }
    let list = session_rpc(&mut b, 14, "session/list", json!({})).await;
    assert_eq!(list["result"]["sessions"].as_array().unwrap().len(), 2);

    for target in [&sid, &other] {
        let result = slash_peer_rpc(&mut a, &sid, 90, &format!("/peer allow {target}"), None).await;
        assert_eq!(result["shared"], true, "{result}");
    }

    // Subscribe B to the second session, then attach it to a running first session.
    let r = session_rpc(&mut b, 15, ATTACH, json!({"sessionId":other})).await;
    assert_eq!(r["result"]["connectionCount"], 2);
    send_json(
        &mut a,
        &json!({"jsonrpc":"2.0","id":4,"method":"session/prompt",
        "params":{"sessionId":sid,"prompt":[{"type":"text","text":"hello"}]}}),
    )
    .await;
    let mut running = false;
    for i in 0..25 {
        let list = session_rpc(&mut b, 100 + i, "session/list", json!({})).await;
        if session_entry(&list, &sid)["_meta"]["running"] == true {
            running = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(running, "turn must be running before attachment");
    let r = session_rpc(&mut b, 16, ATTACH, json!({"sessionId":sid})).await;
    assert_eq!(r["result"]["attached"], true);
    assert_eq!(r["result"]["running"], true);
    assert_eq!(r["result"]["connectionCount"], 2);
    let r = session_rpc(&mut b, 17, ATTACH, json!({"sessionId":sid})).await;
    assert_eq!(r["result"]["connectionCount"], 2, "idempotent");
    read_until(&mut b, |v| {
        (v["params"]["sessionId"] == sid)
            .then(|| extract_chunk_text(v))
            .flatten()
            .filter(|t| t.contains("ATTACH_FANOUT_MARKER"))
    })
    .await;
    let result = read_until(&mut a, |v| (v.get("id") == Some(&json!(4))).then(|| v.clone())).await;
    assert_eq!(result["result"]["stopReason"], "end_turn");
    drain_available(&mut b).await;

    // Detach during a second turn. The other subscription is untouched,
    // no history replay occurs on reattach and the remote turn completes.
    send_json(
        &mut a,
        &json!({"jsonrpc":"2.0","id":5,"method":"session/prompt",
        "params":{"sessionId":sid,"prompt":[{"type":"text","text":"continue"}]}}),
    )
    .await;
    let mut running = false;
    for i in 0..25 {
        let list = session_rpc(&mut b, 200 + i, "session/list", json!({})).await;
        if session_entry(&list, &sid)["_meta"]["running"] == true {
            running = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(running);
    let r = session_rpc(&mut b, 18, DETACH, json!({"sessionId":sid})).await;
    assert_eq!(r["result"]["detached"], true);
    assert_eq!(r["result"]["running"], true);
    assert_eq!(r["result"]["connectionCount"], 1);
    let r = session_rpc(&mut b, 19, DETACH, json!({"sessionId":sid})).await;
    assert_eq!(r["result"]["detached"], false);
    let list = session_rpc(&mut b, 20, "session/list", json!({})).await;
    assert_eq!(session_entry(&list, &other)["_meta"]["connectionCount"], 2);
    let result = read_until(&mut a, |v| (v.get("id") == Some(&json!(5))).then(|| v.clone())).await;
    assert_eq!(result["result"]["stopReason"], "end_turn");
    assert!(
        !drain_available(&mut b)
            .await
            .iter()
            .any(|v| v["params"]["sessionId"] == sid && extract_chunk_text(v).is_some())
    );
    let r = session_rpc(&mut b, 21, ATTACH, json!({"sessionId":sid})).await;
    assert_eq!(r["result"]["running"], false);
    assert!(
        !drain_available(&mut b)
            .await
            .iter()
            .any(|v| v["params"]["sessionId"] == sid && extract_chunk_text(v).is_some()),
        "attach replayed history"
    );
    session_rpc(&mut a, 6, "session/close", json!({"sessionId":sid})).await;
    let list = session_rpc(&mut b, 22, "session/list", json!({})).await;
    assert_eq!(session_entry(&list, &sid)["_meta"]["active"], false);
    assert_eq!(session_entry(&list, &sid)["_meta"]["connectionCount"], 0);
    let r = session_rpc(&mut b, 23, ATTACH, json!({"sessionId":sid})).await;
    assert!(r.get("error").is_some(), "attach restored a closed session: {r}");
    let r = session_rpc(
        &mut b,
        24,
        "session/resume",
        json!({"sessionId":sid,"cwd":cwd,"mcpServers":[]}),
    )
    .await;
    assert!(r.get("error").is_none(), "{r}");
    let list = session_rpc(&mut b, 25, "session/list", json!({})).await;
    assert_eq!(session_entry(&list, &sid)["_meta"]["active"], true);
    assert_eq!(session_entry(&list, &sid)["_meta"]["connectionCount"], 1);
    let _ = child.kill().await;
}

#[tokio::test]
async fn ws_memory_only_session_is_discoverable_and_attachable() {
    let home = TempDir::new().unwrap();
    write_config(home.path(), "http://127.0.0.1:1");
    let addr = format!("127.0.0.1:{}", free_port().await);
    let mut child = spawn_drift_ws(home.path(), &addr);
    wait_for_ws_server(&addr).await;
    let mut a = connect_ws(&addr).await;
    let mut b = connect_ws(&addr).await;
    let init = json!({"protocolVersion":1,"clientCapabilities":{}});
    session_rpc(&mut a, 1, "initialize", init.clone()).await;
    session_rpc(&mut b, 1, "initialize", init).await;
    let cwd = home.path().to_str().unwrap();
    let sid = session_rpc(&mut a, 2, "session/new", json!({"cwd":cwd,"mcpServers":[]})).await
        ["result"]["sessionId"].as_str().unwrap().to_string();
    let list = session_rpc(&mut b, 2, "session/list", json!({})).await;
    assert_eq!(session_entry(&list, &sid)["_meta"]["active"], true);
    assert_eq!(slash_peer_rpc(&mut a, &sid, 3, "/peer allow", None).await["shared"], true);
    let r = session_rpc(&mut b, 3, ATTACH, json!({"sessionId":sid})).await;
    assert_eq!(r["result"]["attached"], true);
    assert_eq!(r["result"]["connectionCount"], 2);
    let _ = child.kill().await;
}

/// Proves the process actually exits when its WebSocket listener fails to
/// bind (e.g. the port is already in use), even while a real ACP client is
/// still holding stdio open (no EOF sent) -- the realistic shape of a
/// long-lived client connection, not a piped-and-closed test harness.
///
/// This is the actual failure mode a naive `main` falls into:
/// `tokio::io::stdin()` is backed by a `spawn_blocking` OS thread blocked in
/// a real blocking `read()` syscall. `tokio::try_join!` cancelling the
/// stdio future's *async* side when the WS bind future errors does NOT stop
/// that underlying thread -- and dropping a `tokio::runtime::Runtime` waits
/// for every outstanding blocking-pool thread to finish first, with no
/// timeout. A `main` that simply returns `Result` from `block_on` (letting
/// the `Runtime` drop normally) hangs forever in that drop instead of
/// actually exiting. Fixed by calling `std::process::exit` directly once
/// `block_on` returns, bypassing the hung drop entirely.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_exits_promptly_when_the_websocket_listener_fails_to_bind_even_with_stdin_held_open()
 {
    let home = TempDir::new().unwrap();
    write_config(home.path(), "http://127.0.0.1:1");

    let port = free_port().await;
    let addr = format!("127.0.0.1:{port}");

    // Occupy the port first so the real `drift` process's own bind fails.
    let _occupier = tokio::net::TcpListener::bind(&addr).await.unwrap();

    // Piped (not null) stdin: held open by this test for the entire
    // duration, exactly like a real ACP client that never sends EOF.
    let mut child = spawn_drift_ws_with_stdio(home.path(), &addr, Stdio::piped(), Stdio::null());
    let _stdin_keep_open = child.stdin.take().expect("child stdin");

    let exit_status = timeout(Duration::from_secs(10), child.wait())
        .await
        .expect(
            "process must exit within 10s of a failed WS bind, even with stdin held open -- \
                 a hang here means main() is blocking in Runtime::drop on stdin's stuck \
                 spawn_blocking thread instead of calling std::process::exit",
        )
        .expect("failed to wait on child process");

    assert!(
        !exit_status.success(),
        "the process must exit with a failure status when its WS listener fails to bind"
    );
}

/// Proves the server actually sends WebSocket ping frames on its own
/// initiative (not just responding to a client's own pings), using
/// `DRIFT_WS_FAST_KEEPALIVE` to shrink the schedule to milliseconds. A
/// client that never sends anything at all -- no prompt, no ping of its
/// own -- must still see at least one `Message::Ping` arrive from the
/// server within a couple of ping intervals.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_server_sends_periodic_pings_on_its_own_initiative() {
    let home = TempDir::new().unwrap();
    write_config(home.path(), "http://127.0.0.1:1");

    let port = free_port().await;
    let addr = format!("127.0.0.1:{port}");
    let mut child = spawn_drift_ws_with_fast_keepalive(home.path(), &addr);
    wait_for_ws_server(&addr).await;

    let mut ws = connect_ws(&addr).await;

    // Read raw frames directly (not through `read_until`'s JSON-parsing
    // filter, which silently drops non-JSON-parseable control frames) so a
    // real `Message::Ping` is actually observable.
    let saw_ping = timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Ping(_))) => return true,
                Some(Ok(_)) => continue,
                _ => return false,
            }
        }
    })
    .await
    .unwrap_or(false);

    assert!(
        saw_ping,
        "the server must send at least one WebSocket ping frame on its own initiative within \
         a few fast keepalive intervals, even when the client never sends anything itself"
    );

    let _ = child.kill().await;
}

/// Proves the server's idle-timeout actually closes a connection that
/// never sends anything at all AND never even responds to the server's own
/// pings. A real `tokio-tungstenite` client can't be used for the "never
/// responds" side of this: it auto-replies to pings internally on every
/// `.next()` poll, so simply not forwarding a pong from application code
/// is not enough to keep the peer genuinely silent. Instead, this test
/// does the WS handshake over a raw `TcpStream` and then reads (to let the
/// OS-level TCP receive buffer drain, matching a peer that received the
/// bytes but never acted on them) without EVER writing anything back --
/// guaranteeing zero frames of any kind flow from this peer to the server
/// for the whole test. Uses `DRIFT_WS_FAST_KEEPALIVE` so the 400ms
/// idle-timeout is observable without waiting on the real production 90s
/// schedule.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_server_closes_a_connection_that_never_responds_at_all() {
    let home = TempDir::new().unwrap();
    write_config(home.path(), "http://127.0.0.1:1");

    let port = free_port().await;
    let addr = format!("127.0.0.1:{port}");
    let mut child = spawn_drift_ws_with_fast_keepalive(home.path(), &addr);
    wait_for_ws_server(&addr).await;

    let mut tcp = tokio::net::TcpStream::connect(&addr).await.expect("raw TCP connect failed");
    let request = format!(
        "GET /acp HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    tcp.write_all(request.as_bytes()).await.expect("failed to send handshake request");

    // Read (and discard) whatever the server sends -- the 101 handshake
    // response, subsequent pings, and eventually its close frame/socket
    // close -- without ever writing another byte back. The read loop ends
    // (0-byte read) once the server actually closes the TCP connection
    // from its side, which is exactly the idle-timeout behavior under
    // test; a genuine hang here (no close within the timeout) fails the
    // test via the outer `timeout`.
    let drained_to_eof = timeout(Duration::from_secs(5), async {
        let mut buf = [0u8; 4096];
        loop {
            match tcp.read(&mut buf).await {
                Ok(0) => return true,
                Ok(_) => continue,
                Err(_) => return true,
            }
        }
    })
    .await
    .unwrap_or(false);

    assert!(
        drained_to_eof,
        "the server must close a connection it never receives any frame from at all once its \
         own idle-timeout elapses, rather than leaking the connection forever"
    );

    let _ = child.kill().await;
}

// Real local ACP slash commands -> real remote Drift ACP over a separate WS
// connection. No local model call or credentials in command text.
async fn slash_peer_rpc(
    ws: &mut WsStream,
    sid: &str,
    id: i64,
    line: &str,
    answer: Option<&str>,
) -> Value {
    send_json(
        ws,
        &json!({"jsonrpc":"2.0","id":id,"method":"session/prompt",
        "params":{"sessionId":sid,"prompt":[{"type":"text","text":line}]}}),
    )
    .await;
    let mut chunks = String::new();
    let mut answered = false;
    loop {
        let frame = read_until(ws, |v| {
            (v["method"] == "session/request_permission"
                || v["method"] == "session/update"
                || v.get("id") == Some(&json!(id)))
            .then(|| v.clone())
        })
        .await;
        if frame["method"] == "session/request_permission" {
            assert!(!answered, "unexpected second approval");
            let answer = answer.expect("unexpected approval");
            let result = if answer == "delete" {
                json!({"outcome":{"outcome":"selected","optionId":"opt-1"}})
            } else if answer == "decline" {
                json!({"outcome":{"outcome":"selected","optionId":"opt-0"}})
            } else {
                json!({"outcome":{"outcome":"selected","optionId":"submit"},"_meta":{"driftCredential":answer}})
            };
            send_json(ws, &json!({"jsonrpc":"2.0","id":frame["id"],"result":result})).await;
            answered = true;
        } else if frame.get("id") == Some(&json!(id)) {
            assert!(frame.get("error").is_none(), "{frame}");
            assert_eq!(answered, answer.is_some());
            break;
        } else if frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk" {
            chunks.push_str(frame["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
    }
    serde_json::from_str(&chunks).unwrap_or(json!(chunks))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_peer_slash_commands_control_remote_sessions_without_local_model() {
    let remote_llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(chat_completion_body("PEER_SLASH_REPLY")),
        )
        .mount(&remote_llm)
        .await;
    let local_llm = MockServer::start().await;
    let home = TempDir::new().unwrap();
    let remote_home = TempDir::new().unwrap();
    write_config(home.path(), &local_llm.uri());
    write_config(remote_home.path(), &remote_llm.uri());
    let remote_port = free_port().await;
    let remote_addr = format!("127.0.0.1:{remote_port}");
    let mut remote = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args([
            "acp",
            "--loop",
            "__e2e_none__",
            "--listen",
            &remote_addr,
            "--listen-secret",
            "peer-e2e-token",
        ])
        .env("HOME", remote_home.path())
        .env("USERPROFILE", remote_home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_for_ws_server(&remote_addr).await;
    let local_addr = format!("127.0.0.1:{}", free_port().await);
    let mut local = spawn_drift_ws(home.path(), &local_addr);
    wait_for_ws_server(&local_addr).await;
    let mut ws = connect_ws(&local_addr).await;
    session_rpc(&mut ws, 1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{}}))
        .await;
    let sid = session_rpc(&mut ws, 2, "session/new", json!({"cwd":home.path(),"mcpServers":[]}))
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let advertised = read_until(&mut ws, |v| {
        (v["params"]["update"]["sessionUpdate"] == "available_commands_update").then(|| v.clone())
    })
    .await;
    assert!(
        advertised["params"]["update"]["availableCommands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "peer")
    );
    let list = slash_peer_rpc(&mut ws, &sid, 3, "/peer list", None).await;
    assert_eq!(list["peers"], json!([]));
    let opened = slash_peer_rpc(
        &mut ws,
        &sid,
        4,
        &format!("/peer open 127.0.0.1 {remote_port} token"),
        Some("peer-e2e-token"),
    )
    .await;
    assert_eq!(opened["agent_key"], "a1");
    assert_eq!(opened["attached_sessions"], json!([]));
    assert!(!opened.to_string().contains("peer-e2e-token"));
    let list = slash_peer_rpc(&mut ws, &sid, 5, "/peer a1 list", None).await;
    assert_eq!(list["sessions"], json!([]));
    let created = slash_peer_rpc(
        &mut ws,
        &sid,
        6,
        &format!("/peer a1 new '{}'", remote_home.path().display()),
        None,
    )
    .await;
    let rsid = created["session_id"].as_str().unwrap().to_string();
    let list = slash_peer_rpc(&mut ws, &sid, 7, "/peer a1 list --active", None).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    let list = slash_peer_rpc(&mut ws, &sid, 8, "/peer a1 list --running", None).await;
    assert_eq!(list["sessions"], json!([]));
    let detached = slash_peer_rpc(&mut ws, &sid, 9, &format!("/peer a1 detach {rsid}"), None).await;
    assert_eq!(detached["result"]["detached"], true);
    let attached =
        slash_peer_rpc(&mut ws, &sid, 10, &format!("/peer a1 attach {rsid}"), None).await;
    assert_eq!(attached["result"]["attached"], true);
    let sent =
        slash_peer_rpc(&mut ws, &sid, 11, &format!("/peer a1 send {rsid} Hello from slash"), None)
            .await;
    assert!(sent["text"].as_str().unwrap().contains("PEER_SLASH_REPLY"));
    let loaded = slash_peer_rpc(&mut ws, &sid, 12, &format!("/peer a1 load {rsid}"), None).await;
    let history = loaded["result"]["history"].as_str().unwrap();
    assert!(history.contains("Hello from slash"), "{history}");
    assert!(history.contains("PEER_SLASH_REPLY"), "{history}");
    let cancelled_delete =
        slash_peer_rpc(&mut ws, &sid, 13, &format!("/peer a1 delete {rsid}"), Some("decline"))
            .await;
    assert!(cancelled_delete.as_str().unwrap().contains("deletion cancelled"));
    let closed = slash_peer_rpc(&mut ws, &sid, 14, "/peer close a1", None).await;
    assert_eq!(closed["closed"], true);
    let reopened = slash_peer_rpc(&mut ws, &sid, 15, "/peer open a1", Some("peer-e2e-token")).await;
    assert_eq!(reopened["agent_key"], "a1");
    assert_eq!(reopened["attached_sessions"], json!([]));
    let listed = slash_peer_rpc(&mut ws, &sid, 16, "/peer a1", None).await;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    let deleted =
        slash_peer_rpc(&mut ws, &sid, 17, &format!("/peer a1 delete {rsid}"), Some("delete")).await;
    assert_eq!(deleted["action"], "delete");
    let listed = slash_peer_rpc(&mut ws, &sid, 18, "/peer a1 list", None).await;
    assert_eq!(listed["sessions"], json!([]));
    assert_eq!(
        local_llm.received_requests().await.unwrap().len(),
        0,
        "slash commands reached the local LLM"
    );
    let _ = local.kill().await;
    let _ = remote.kill().await;
}

#[cfg(feature = "chat")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_peer_interactive_mode_routes_input_remotely_and_leaves_session_open() {
    let remote_llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(chat_completion_body("REMOTE_FOCUS_REPLY")),
        )
        .mount(&remote_llm)
        .await;
    let local_llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(chat_completion_body("LOCAL_AFTER_LEAVE")),
        )
        .mount(&local_llm)
        .await;
    let home = TempDir::new().unwrap();
    let remote_home = TempDir::new().unwrap();
    write_config(home.path(), &local_llm.uri());
    write_config(remote_home.path(), &remote_llm.uri());
    let port = free_port().await;
    let addr = format!("127.0.0.1:{port}");
    let mut remote = spawn_drift_ws(remote_home.path(), &addr);
    wait_for_ws_server(&addr).await;
    let mut monitor = connect_ws(&addr).await;
    session_rpc(
        &mut monitor,
        1,
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":{}}),
    )
    .await;
    let sid = session_rpc(
        &mut monitor,
        2,
        "session/new",
        json!({"cwd":remote_home.path(),"mcpServers":[]}),
    )
    .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(slash_peer_rpc(&mut monitor, &sid, 3, "/peer allow", None).await["shared"], true);
    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "chat", "--no-session-persistence"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut transcript = Vec::new();
    async fn expect_text(
        output: &mut BufReader<ChildStdout>,
        transcript: &mut Vec<u8>,
        marker: &str,
    ) {
        // PeerFocus prints and flushes streamed text chunks without a newline.
        // A chunk may follow the RPC completion line, so read_line can wait
        // forever while the child waits for the next command. Match raw bytes
        // across reads (including split UTF-8) instead of waiting for lines.
        let result = timeout(Duration::from_secs(15), async {
            while !transcript.windows(marker.len()).any(|w| w == marker.as_bytes()) {
                if output.read_buf(transcript).await.unwrap() == 0 {
                    return false;
                }
            }
            true
        })
        .await;
        assert!(
            matches!(result, Ok(true)),
            "missing {marker}; transcript: {:?}",
            String::from_utf8_lossy(transcript)
        );
    }
    input.write_all(format!("/peer open 127.0.0.1 {port} token\n").as_bytes()).await.unwrap();
    expect_text(&mut output, &mut transcript, "input is hidden").await;
    input.write_all(b"fake-test-token\n").await.unwrap();
    expect_text(&mut output, &mut transcript, "\"agent_key\": \"a1\"").await;
    input.write_all(format!("/peer a1 enter {sid}\n").as_bytes()).await.unwrap();
    expect_text(&mut output, &mut transcript, "Entered remote session").await;
    input.write_all(b"remote focus message\n").await.unwrap();
    expect_text(&mut output, &mut transcript, "Remote turn:").await;
    expect_text(&mut output, &mut transcript, "REMOTE_FOCUS_REPLY").await;
    input.write_all(b"/leave\n").await.unwrap();
    expect_text(&mut output, &mut transcript, "Returned to local session").await;
    input.write_all(b"local focus message\n").await.unwrap();
    expect_text(&mut output, &mut transcript, "LOCAL_AFTER_LEAVE").await;
    input.write_all(b"exit\n").await.unwrap();
    drop(input);
    assert!(timeout(Duration::from_secs(10), child.wait()).await.unwrap().unwrap().success());
    assert!(!String::from_utf8_lossy(&transcript).contains("fake-test-token"));
    let list = session_rpc(&mut monitor, 3, "session/list", json!({})).await;
    assert_eq!(session_entry(&list, &sid)["_meta"]["active"], true);
    let local_requests = local_llm.received_requests().await.unwrap();
    let remote_requests = remote_llm.received_requests().await.unwrap();
    assert_eq!(local_requests.len(), 1);
    assert_eq!(remote_requests.len(), 1);
    let local_body = String::from_utf8_lossy(&local_requests[0].body);
    let remote_body = String::from_utf8_lossy(&remote_requests[0].body);
    assert!(local_body.contains("local focus message"));
    assert!(!local_body.contains("remote focus message"));
    assert!(remote_body.contains("remote focus message"));
    assert!(!remote_body.contains("local focus message"));
    let _ = remote.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_sharing_is_opt_in_and_deny_revokes_existing_access() {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(chat_completion_body("PRIVATE_TURN_MARKER")),
        )
        .mount(&llm)
        .await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &llm.uri());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let mut child = spawn_drift_ws(home.path(), &addr);
    wait_for_ws_server(&addr).await;
    let mut local = connect_ws(&addr).await;
    let mut peer = connect_ws(&addr).await;
    session_rpc(&mut local, 1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{}}))
        .await;
    session_rpc(
        &mut peer,
        1,
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":{},"_meta":{"cc.leafai/peerClient":true}}),
    )
    .await;
    let cwd = home.path().to_str().unwrap();
    let sid = session_rpc(&mut local,2,"session/new",json!({"cwd":cwd,"mcpServers":[]})).await
        ["result"]["sessionId"].as_str().unwrap().to_string();
    let second = session_rpc(&mut local, 3, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let list = session_rpc(&mut peer, 2, "session/list", json!({})).await;
    assert_eq!(list["result"]["sessions"], json!([]));
    for (i, method) in [
        ATTACH,
        DETACH,
        "session/load",
        "session/resume",
        "session/prompt",
        "session/close",
        "session/delete",
    ]
    .into_iter()
    .enumerate()
    {
        let response = session_rpc(&mut peer,10+i as i64,method,json!({"sessionId":sid,"cwd":cwd,"mcpServers":[],"prompt":[{"type":"text","text":"unshared"}]})).await;
        assert!(response.get("error").is_some(), "{method}: {response}");
    }
    assert_eq!(
        slash_peer_rpc(&mut local, &sid, 20, "/peer allowed", None).await["allowed"],
        json!([])
    );
    assert_eq!(slash_peer_rpc(&mut local, &sid, 21, "/peer allow", None).await["shared"], true);
    assert_eq!(
        slash_peer_rpc(&mut local, &sid, 22, &format!("/peer allow {second}"), None).await["shared"],
        true
    );
    let list = session_rpc(&mut peer, 23, "session/list", json!({})).await;
    assert_eq!(list["result"]["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(
        session_rpc(&mut peer, 24, ATTACH, json!({"sessionId":sid})).await["result"]["attached"],
        true
    );
    assert_eq!(
        session_rpc(&mut peer, 25, ATTACH, json!({"sessionId":second})).await["result"]["attached"],
        true
    );
    let reply = slash_peer_rpc(&mut peer, &sid, 26, "/peer deny", None).await;
    assert!(reply.as_str().unwrap().contains("only available to direct users"));
    let denied = slash_peer_rpc(&mut local, &sid, 27, "/peer deny", None).await;
    assert_eq!(denied["shared"], false);
    assert_eq!(denied["revoked_connections"], 1);
    let revoked = read_until(&mut peer, |v| {
        (v["method"] == "_cc.leafai/session/revoked" && v["params"]["sessionId"] == sid)
            .then(|| v.clone())
    })
    .await;
    assert_eq!(revoked["params"]["sessionId"], sid);

    assert_eq!(
        slash_peer_rpc(&mut local, &sid, 28, "/peer allowed", None).await["allowed"],
        json!([second])
    );
    let list = session_rpc(&mut peer, 29, "session/list", json!({})).await;
    assert_eq!(list["result"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(session_entry(&list, &second)["_meta"]["connectionCount"], 2);
    let list = session_rpc(&mut local, 30, "session/list", json!({})).await;
    assert_eq!(session_entry(&list, &sid)["_meta"]["active"], true);
    assert_eq!(session_entry(&list, &sid)["_meta"]["connectionCount"], 1);
    for (i, method) in [
        ATTACH,
        DETACH,
        "session/load",
        "session/resume",
        "session/prompt",
        "session/close",
        "session/delete",
    ]
    .into_iter()
    .enumerate()
    {
        let response = session_rpc(&mut peer,40+i as i64,method,json!({"sessionId":sid,"cwd":cwd,"mcpServers":[],"prompt":[{"type":"text","text":"denied"}]})).await;
        assert!(response.get("error").is_some(), "{method}: {response}");
    }
    drain_available(&mut peer).await;
    let response = session_rpc(
        &mut local,
        50,
        "session/prompt",
        json!({"sessionId":sid,"prompt":[{"type":"text","text":"local still works"}]}),
    )
    .await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert!(
        !drain_available(&mut peer)
            .await
            .iter()
            .any(|v| v["params"]["sessionId"] == sid && extract_chunk_text(v).is_some())
    );
    assert_eq!(llm.received_requests().await.unwrap().len(), 1);
    assert_eq!(slash_peer_rpc(&mut local, &sid, 51, "/peer allow", None).await["shared"], true);
    assert_eq!(
        session_rpc(&mut peer, 52, ATTACH, json!({"sessionId":sid})).await["result"]["attached"],
        true
    );
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_prompts_are_fifo_and_abort_only_cancels_active_turn() {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let last = body["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
            let reply = if last.contains("FIRST_SLOW") {
                "FIRST_REPLY"
            } else if last.contains("SECOND_KEEP") {
                "SECOND_REPLY"
            } else {
                "THIRD_REPLY"
            };
            let result = ResponseTemplate::new(200).set_body_json(chat_completion_body(reply));
            if last.contains("FIRST_SLOW") {
                result.set_delay(Duration::from_secs(10))
            } else {
                result
            }
        })
        .mount(&llm)
        .await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &llm.uri());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let mut child = spawn_drift_ws(home.path(), &addr);
    wait_for_ws_server(&addr).await;
    let mut a = connect_ws(&addr).await;
    let mut b = connect_ws(&addr).await;
    let mut c = connect_ws(&addr).await;
    for ws in [&mut a, &mut b, &mut c] {
        session_rpc(ws, 1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{}}))
            .await;
    }
    let sid = session_rpc(&mut a, 2, "session/new", json!({"cwd":home.path(),"mcpServers":[]}))
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(slash_peer_rpc(&mut a, &sid, 3, "/peer allow", None).await["shared"], true);
    send_json(&mut a,&json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"FIRST_SLOW"}]}})).await;
    timeout(Duration::from_secs(5), async {
        loop {
            if llm.received_requests().await.unwrap().len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    // A second ordinary ACP request waits; it may not cancel the first.
    send_json(&mut b,&json!({"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"SECOND_KEEP"}]}})).await;
    timeout(Duration::from_secs(4), async {
        loop {
            let list = session_rpc(&mut c, 6, "session/list", json!({})).await;
            if session_entry(&list, &sid)["_meta"]["queueLength"] == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    // Third and fourth prompts accepted immediately, independent of the sender.
    let started = std::time::Instant::now();
    let removed = session_rpc(
        &mut c,
        7,
        "_cc.leafai/session/enqueue",
        json!({"sessionId":sid,"prompt":"REMOVE_THIS","notify":true}),
    )
    .await;
    let kept = session_rpc(
        &mut c,
        8,
        "_cc.leafai/session/enqueue",
        json!({"sessionId":sid,"prompt":"THIRD_KEEP","notify":true}),
    )
    .await;
    assert_eq!(removed["result"]["status"], "accepted");
    assert_eq!(kept["result"]["status"], "accepted");
    assert!(started.elapsed() < Duration::from_secs(3));
    let removed_id = removed["result"]["request_id"].as_str().unwrap();
    let kept_id = kept["result"]["request_id"].as_str().unwrap().to_string();
    let list = session_rpc(&mut c, 9, "session/list", json!({})).await;
    assert_eq!(session_entry(&list, &sid)["_meta"]["queueLength"], 3);
    assert_eq!(llm.received_requests().await.unwrap().len(), 1);
    drop(c);
    // Queue control must work out of band even while A's model is waiting.
    let mut control = connect_ws(&addr).await;
    session_rpc(
        &mut control,
        1,
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":{}}),
    )
    .await;
    let removed_reply =
        slash_peer_rpc(&mut control, &sid, 10, &format!("/queue remove {removed_id}"), None).await;
    assert!(removed_reply.as_str().unwrap().contains("Pending prompt removed"), "{removed_reply}");
    let abort = slash_peer_rpc(&mut control, &sid, 11, "/abort", None).await;
    assert!(abort.as_str().unwrap().contains("Turn cancelled"), "{abort}");
    let first = read_until(&mut a, |v| (v["id"] == 4).then(|| v.clone())).await;
    assert_eq!(first["result"]["stopReason"], "cancelled");
    let second = read_until(&mut b, |v| (v["id"] == 5).then(|| v.clone())).await;
    assert_eq!(second["result"]["stopReason"], "end_turn");
    let finished = read_until(&mut a, |v| {
        (v["method"] == "_cc.leafai/session/queueComplete" && v["params"]["request_id"] == kept_id)
            .then(|| v.clone())
    })
    .await;
    assert_eq!(finished["params"]["status"], "completed");
    let requests = llm.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    let last_messages: Vec<String> = requests
        .iter()
        .map(|r| {
            let v: Value = serde_json::from_slice(&r.body).unwrap();
            v["messages"].as_array().unwrap().last().unwrap()["content"].to_string()
        })
        .collect();
    assert!(last_messages[0].contains("FIRST_SLOW"));
    assert!(last_messages[1].contains("SECOND_KEEP"));
    assert!(last_messages[2].contains("THIRD_KEEP"));
    let list = session_rpc(&mut control, 12, "session/list", json!({})).await;
    assert_eq!(session_entry(&list, &sid)["_meta"]["queueLength"], 0);
    let _ = child.kill().await;
}

#[tokio::test]
async fn thinking_level_is_advertised_and_applied_to_non_chatgpt_sessions() {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(chat_completion_body("thinking reply")),
        )
        .mount(&llm)
        .await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &llm.uri());
    let config = home.path().join(".drift/config.yaml");
    let yaml =
        std::fs::read_to_string(&config).unwrap().replace("model: gpt-4o-mini", "model: glm-5.2");
    std::fs::write(config, yaml).unwrap();
    let addr = format!("127.0.0.1:{}", free_port().await);
    let mut child = spawn_drift_ws(home.path(), &addr);
    wait_for_ws_server(&addr).await;
    let mut ws = connect_ws(&addr).await;
    session_rpc(&mut ws, 1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{}}))
        .await;
    let created =
        session_rpc(&mut ws, 2, "session/new", json!({"cwd":home.path(),"mcpServers":[]})).await;
    let sid = created["result"]["sessionId"].as_str().unwrap().to_string();
    assert_eq!(
        created["result"]["_meta"]["thinkingLevel"]["options"],
        json!(["default", "none", "high", "max"])
    );
    let invalid = session_rpc(
        &mut ws,
        3,
        "session/set_config_option",
        json!({"sessionId":sid,"configId":"reasoning_effort","value":"medium"}),
    )
    .await;
    assert!(invalid.get("error").is_some(), "{invalid}");
    let changed = session_rpc(
        &mut ws,
        4,
        "session/set_config_option",
        json!({"sessionId":sid,"configId":"reasoning_effort","value":"max"}),
    )
    .await;
    assert_eq!(changed["result"]["_meta"]["thinkingLevel"]["currentValue"], "max");
    let reply = session_rpc(
        &mut ws,
        5,
        "session/prompt",
        json!({"sessionId":sid,"prompt":[{"type":"text","text":"test effort"}]}),
    )
    .await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    let restored = session_rpc(
        &mut ws,
        6,
        "session/set_config_option",
        json!({"sessionId":sid,"configId":"reasoning_effort","value":"default"}),
    )
    .await;
    assert_eq!(restored["result"]["_meta"]["thinkingLevel"]["currentValue"], "default");
    let reply = session_rpc(
        &mut ws,
        7,
        "session/prompt",
        json!({"sessionId":sid,"prompt":[{"type":"text","text":"test default"}]}),
    )
    .await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    let requests = llm.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let first: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let second: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(first["reasoning_effort"], "max");
    assert_eq!(first["thinking"]["type"], "enabled");
    assert!(second.get("reasoning_effort").is_none());
    assert!(second.get("thinking").is_none());
    let _ = child.kill().await;
}

#[tokio::test]
async fn inline_attachments_reach_provider_and_survive_session_load() {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(chat_completion_body("attachment reply")),
        )
        .mount(&llm)
        .await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &llm.uri());
    // The shared WS rig disables persistence; this test explicitly exercises restart.
    let spawn_persistent = |addr: &str| {
        Command::new(env!("CARGO_BIN_EXE_drift"))
            .args(["--log-level", "error", "acp", "--loop", "__e2e_none__", "--listen", addr])
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .current_dir(home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let addr = format!("127.0.0.1:{}", free_port().await);
    let mut child = spawn_persistent(&addr);
    wait_for_ws_server(&addr).await;
    let mut ws = connect_ws(&addr).await;
    let init =
        session_rpc(&mut ws, 1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{}}))
            .await;
    assert_eq!(init["result"]["agentCapabilities"]["promptCapabilities"]["image"], true);
    assert_eq!(init["result"]["agentCapabilities"]["promptCapabilities"]["embeddedContext"], true);
    let sid = session_rpc(&mut ws, 2, "session/new", json!({"cwd":home.path(),"mcpServers":[]}))
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let bad=session_rpc(&mut ws,3,"session/prompt",json!({"sessionId":sid,"prompt":[{"type":"image","data":"not base64","mimeType":"image/png"}]})).await;
    assert!(bad.get("error").is_some(), "{bad}");
    let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
    let response=session_rpc(&mut ws,4,"session/prompt",json!({"sessionId":sid,"prompt":[
        {"type":"resource","resource":{"uri":"attachment:///notes.txt","text":"ATTACHED_TEXT_MARKER","mimeType":"text/plain"}},
        {"type":"image","uri":"attachment:///pixel.png","mimeType":"image/png","data":image}
    ]})).await;
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let requests = llm.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(body.contains("ATTACHED_TEXT_MARKER"), "{body}");
    assert!(body.contains(image), "image did not reach provider");
    let _ = child.kill().await;
    let addr = format!("127.0.0.1:{}", free_port().await);
    let mut child = spawn_persistent(&addr);
    wait_for_ws_server(&addr).await;
    let mut ws = connect_ws(&addr).await;
    session_rpc(&mut ws, 1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{}}))
        .await;
    send_json(&mut ws,&json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":sid,"cwd":home.path(),"mcpServers":[]}})).await;
    let image_update = read_until(&mut ws, |v| {
        (v["method"] == "session/update"
            && v["params"]["update"]["sessionUpdate"] == "user_message_chunk"
            && v["params"]["update"]["content"]["type"] == "image")
            .then(|| v.clone())
    })
    .await;
    assert_eq!(image_update["params"]["update"]["content"]["data"], image);
    let _ = child.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_turn_finishes_once_offline_and_replays_after_reconnect() {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(800))
                .set_body_json(chat_completion_body("OFFLINE_FINISHED")),
        )
        .mount(&llm)
        .await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &llm.uri());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let mut child = spawn_drift_ws(home.path(), &addr);
    wait_for_ws_server(&addr).await;
    let init = json!({"protocolVersion":1,"clientCapabilities":{}});
    let mut a = connect_ws(&addr).await;
    session_rpc(&mut a, 1, "initialize", init.clone()).await;
    let session =
        session_rpc(&mut a, 2, "session/new", json!({"cwd":home.path(),"mcpServers":[]})).await;
    let id = session["result"]["sessionId"].as_str().unwrap();
    for n in 3..=4 {
        send_json(
            &mut a,
            &json!({"jsonrpc":"2.0","id":n,"method":"session/prompt",
            "params":{"sessionId":id,"_meta":{"cc.leafai/keepRunning":true},
            "prompt":[{"type":"text","text":format!("offline {n}")}]}}),
        )
        .await;
    }
    let poll = json!({"_meta":{"cc.leafai/sessionPoll":true}});
    let list = session_rpc(&mut a, 5, "session/list", poll.clone()).await;
    assert_eq!(session_entry(&list, id)["_meta"]["running"], true);
    drop(a);
    // Nobody is connected when the first turn finishes and the queued turn starts.
    timeout(Duration::from_secs(8), async {
        while llm.received_requests().await.unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("the queued prompt should also run offline");
    let mut b = connect_ws(&addr).await;
    session_rpc(&mut b, 1, "initialize", init).await;
    timeout(Duration::from_secs(8), async {
        loop {
            let list = session_rpc(&mut b, 2, "session/list", poll.clone()).await;
            if session_entry(&list, id)["_meta"]["running"] == false {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    send_json(&mut b,&json!({"jsonrpc":"2.0","id":3,"method":"session/load",
        "params":{"sessionId":id,"cwd":home.path(),"mcpServers":[],"_meta":{"cc.leafai/activeOnly":true}}})).await;
    read_until(&mut b, |v| extract_chunk_text(v).filter(|t| t.contains("OFFLINE_FINISHED"))).await;
    assert_eq!(llm.received_requests().await.unwrap().len(), 2);
    let _ = child.kill().await;
}

/// A delegation is marked as one in the session poll, and closing it (a viewer
/// closing its tab) must leave the background work running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_closing_a_delegation_session_leaves_it_running() {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(|request: &wiremock::Request| {
            let body = String::from_utf8_lossy(&request.body);
            let ok = ResponseTemplate::new(200);
            if !body.contains("please delegate") {
                // The delegation's own turn: slow enough to be closed mid-flight.
                ok.set_delay(Duration::from_secs(3))
                    .set_body_json(chat_completion_body("child done"))
            } else if !body.contains("call_delegate") {
                ok.set_body_json(tool_call_completion_body(
                    "call_delegate",
                    "delegate",
                    r#"{"prompt":"child task"}"#,
                ))
            } else {
                ok.set_body_json(chat_completion_body("parent done"))
            }
        })
        .mount(&llm)
        .await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &llm.uri());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let mut server = spawn_drift_ws(home.path(), &addr);
    wait_for_ws_server(&addr).await;
    let mut ws = connect_ws(&addr).await;
    let init = json!({"protocolVersion":1,"clientCapabilities":{}});
    session_rpc(&mut ws, 1, "initialize", init).await;
    let cwd = home.path().to_str().unwrap();
    let parent =
        session_rpc(&mut ws, 2, "session/new", json!({"cwd":cwd,"mcpServers":[]})).await["result"]
            ["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
    let prompt = |text: &str| json!({"sessionId":parent,"prompt":[{"type":"text","text":text}]});
    session_rpc(&mut ws, 3, "session/prompt", prompt("please delegate")).await;

    let child = format!("{parent}-1");
    let poll = json!({"_meta":{"cc.leafai/sessionPoll":true}});
    let list = session_rpc(&mut ws, 4, "session/list", poll.clone()).await;
    assert_eq!(session_entry(&list, &child)["_meta"]["delegate"], true);
    assert!(session_entry(&list, &parent)["_meta"].get("delegate").is_none());
    let state = &session_entry(&list, &child)["_meta"]["delegation"];
    assert_eq!(state["status"], "running");
    assert_eq!(state["parentSessionId"], parent.as_str());

    let closed = session_rpc(&mut ws, 5, "session/close", json!({"sessionId":child})).await;
    assert!(closed.get("error").is_none(), "close failed: {closed}");
    let list = session_rpc(&mut ws, 6, "session/list", poll).await;
    assert_eq!(session_entry(&list, &child)["_meta"]["active"], true);

    let mut listing = String::new();
    for id in 10..100 {
        send_json(
            &mut ws,
            &json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":prompt("/delegate")}),
        )
        .await;
        listing.clear();
        read_until(&mut ws, |v| {
            if v["params"]["sessionId"] == parent.as_str()
                && let Some(text) = extract_chunk_text(v)
            {
                listing.push_str(&text);
            }
            (v.get("id") == Some(&json!(id))).then_some(())
        })
        .await;
        if !listing.contains("running") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(listing.contains("completed"), "delegation did not complete: {listing}");
    let poll = json!({"_meta":{"cc.leafai/sessionPoll":true}});
    let list = session_rpc(&mut ws, 200, "session/list", poll).await;
    assert_eq!(session_entry(&list, &child)["_meta"]["delegation"]["status"], "completed");
    let _ = server.kill().await;
}

// ---- `drift acp --attach` -------------------------------------------------------------

/// A bridge to the daemon at `addr`, its stderr in `home/attach-stderr.log`.
fn spawn_attach(home: &std::path::Path, addr: &str, env: &[(&str, &str)]) -> Child {
    let log = std::fs::File::create(home.join("attach-stderr.log")).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_drift"));
    cmd.args(["acp", "--stream", "--attach", addr])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("HTTP_PROXY", "http://127.0.0.1:9") // not for this machine
        .env_remove("DRIFT_ATTACH_SECRET")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log))
        .kill_on_drop(true);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.spawn().expect("spawn drift acp --attach")
}

async fn exit_of(mut child: Child) -> std::process::ExitStatus {
    tokio::time::timeout(std::time::Duration::from_secs(20), child.wait())
        .await
        .expect("the bridge did not exit")
        .unwrap()
}

#[tokio::test]
async fn attach_serves_stdio_from_the_daemon_and_ends_with_it() {
    let home = tempfile::tempdir().unwrap();
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(chat_completion_body("from the daemon")),
        )
        .mount(&mock)
        .await;
    write_config(home.path(), &mock.uri());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let mut daemon = spawn_drift_ws_with_fast_keepalive(home.path(), &addr);
    wait_for_ws_server(&addr).await;

    // The bridge's own home is empty: it needs no configuration and no provider.
    let own = tempfile::tempdir().unwrap();
    let mut bridge = spawn_attach(own.path(), &addr, &[]);
    let mut stdin = bridge.stdin.take().unwrap();
    let mut reader = BufReader::new(bridge.stdout.take().unwrap());
    let reply = |id: i64| move |v: &Value| (v["id"] == json!(id)).then(|| v.clone());
    send_stdio(
        &mut stdin,
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    )
    .await;
    let init: Value = read_until_stdio(&mut reader, reply(1)).await;
    assert!(init["result"]["agentCapabilities"].is_object(), "{init}");
    let cwd = own.path().to_str().unwrap();
    send_stdio(&mut stdin, 2, "session/new", json!({"cwd": cwd, "mcpServers": []})).await;
    let new: Value = read_until_stdio(&mut reader, reply(2)).await;
    let session = new["result"]["sessionId"].as_str().unwrap().to_string();

    // Idle past the daemon's keepalive: its pings must be answered.
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    send_stdio(
        &mut stdin,
        3,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "hi"}]}),
    )
    .await;
    let mut said = String::new();
    let done: Value = read_until_stdio(&mut reader, |v| {
        said.push_str(&extract_chunk_text(v).unwrap_or_default());
        (v["id"] == json!(3)).then(|| v.clone())
    })
    .await;
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    assert_eq!(said, "from the daemon");

    daemon.kill().await.unwrap();
    assert!(!exit_of(bridge).await.success(), "losing the daemon is a failure");
    let log = std::fs::read_to_string(own.path().join("attach-stderr.log")).unwrap();
    assert!(log.contains("connection to the drift daemon ended"), "{log}");
}

#[tokio::test]
async fn attach_ends_well_with_its_input_and_fails_without_a_daemon() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "http://127.0.0.1:1");
    let addr = format!("127.0.0.1:{}", free_port().await);

    let mut bridge = spawn_attach(home.path(), &addr, &[]);
    let mut out = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut bridge.stdout.take().unwrap(), &mut out)
        .await
        .unwrap();
    assert!(!exit_of(bridge).await.success());
    assert!(out.is_empty(), "no agent was started: {out}");
    let log = std::fs::read_to_string(home.path().join("attach-stderr.log")).unwrap();
    assert!(log.contains("no drift daemon at"), "{log}");

    let _daemon = spawn_drift_ws(home.path(), &addr);
    wait_for_ws_server(&addr).await;
    let mut bridge = spawn_attach(home.path(), &addr, &[]);
    let mut stdin = bridge.stdin.take().unwrap();
    let mut reader = BufReader::new(bridge.stdout.take().unwrap());
    send_stdio(
        &mut stdin,
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    )
    .await;
    drop(stdin); // what was asked before the end is still answered
    let init: Value =
        read_until_stdio(&mut reader, |v| (v["id"] == json!(1)).then(|| v.clone())).await;
    assert!(init["result"].is_object(), "{init}");
    assert!(exit_of(bridge).await.success());
}

#[tokio::test]
async fn attach_takes_the_listen_secret_from_the_environment() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "http://127.0.0.1:1");
    let addr = format!("127.0.0.1:{}", free_port().await);
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_drift"));
    daemon
        .args(["acp", "--loop", "__e2e_none__", "--listen", &addr, "--listen-secret", "s3 cr&t"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let _daemon = daemon.spawn().unwrap();
    wait_for_port(&addr).await;

    // Another home than the daemon's: its socket, which wants no secret, is not found there.
    let own = tempfile::tempdir().unwrap();
    let refused = spawn_attach(own.path(), &addr, &[]);
    assert!(!exit_of(refused).await.success());
    let log = std::fs::read_to_string(own.path().join("attach-stderr.log")).unwrap();
    assert!(log.contains("DRIFT_ATTACH_SECRET") && !log.contains("cr&t"), "{log}");

    let mut bridge = spawn_attach(own.path(), &addr, &[("DRIFT_ATTACH_SECRET", "s3 cr&t")]);
    let mut stdin = bridge.stdin.take().unwrap();
    let mut reader = BufReader::new(bridge.stdout.take().unwrap());
    send_stdio(
        &mut stdin,
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    )
    .await;
    let init: Value =
        read_until_stdio(&mut reader, |v| (v["id"] == json!(1)).then(|| v.clone())).await;
    assert!(init["result"].is_object(), "{init}");
}

async fn wait_for_port(addr: &str) {
    for _ in 0..200 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("nothing listens on {addr}");
}

/// `--session` is the same whether this process is the agent or relays to a daemon.
#[tokio::test]
async fn the_first_new_session_resumes_the_named_one_with_and_without_attach() {
    let home = tempfile::tempdir().unwrap();
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body("noted")))
        .mount(&mock)
        .await;
    write_config(home.path(), &mock.uri());
    let drift = |args: &[&str], stdio: fn() -> Stdio| {
        Command::new(env!("CARGO_BIN_EXE_drift"))
            .args(["acp", "--loop", "__e2e_none__"])
            .args(args)
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .current_dir(home.path())
            .stdin(stdio())
            .stdout(stdio())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let cwd = home.path().to_str().unwrap().to_string();
    let new = json!({"cwd": cwd, "mcpServers": []});

    // A session with something said in it.
    let mut first = drift(&[], Stdio::piped);
    let mut stdin = first.stdin.take().unwrap();
    let mut reader = BufReader::new(first.stdout.take().unwrap());
    let reply = |id: i64| move |v: &Value| (v["id"] == json!(id)).then(|| v.clone());
    send_stdio(&mut stdin, 1, "session/new", new.clone()).await;
    let made: Value = read_until_stdio(&mut reader, reply(1)).await;
    let session = made["result"]["sessionId"].as_str().unwrap().to_string();
    send_stdio(
        &mut stdin,
        2,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "remember the heron"}]}),
    )
    .await;
    let _: Value = read_until_stdio(&mut reader, reply(2)).await;
    drop(stdin);
    assert!(exit_of(first).await.success());

    let addr = format!("127.0.0.1:{}", free_port().await);
    let _daemon = drift(&["--listen", &addr], Stdio::null);
    wait_for_port(&addr).await;

    for attached in [false, true] {
        let client = |id: &str| match attached {
            true => drift_attach(home.path(), &addr, id),
            false => drift(&["--session", id], Stdio::piped),
        };
        let mut child = client(&session);
        let mut stdin = child.stdin.take().unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        send_stdio(&mut stdin, 1, "session/new", new.clone()).await;
        let resumed: Value = read_until_stdio(&mut reader, reply(1)).await;
        assert_eq!(resumed["result"]["sessionId"], json!(session), "{attached}: {resumed}");
        assert!(resumed["result"]["modes"].is_object(), "{attached}: {resumed}");
        let history: Value = read_until_stdio(&mut reader, |v| {
            v.to_string().contains("remember the heron").then(|| v.clone())
        })
        .await;
        assert_eq!(history["params"]["sessionId"], json!(session), "{attached}");
        send_stdio(&mut stdin, 2, "session/new", new.clone()).await;
        let other: Value = read_until_stdio(&mut reader, reply(2)).await;
        assert_ne!(other["result"]["sessionId"], json!(session), "{attached}");
        assert!(other["result"]["sessionId"].is_string(), "{attached}: {other}");
        drop(stdin);
        assert!(exit_of(child).await.success(), "{attached}");

        let mut child = client("20000101000000");
        let mut stdin = child.stdin.take().unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        for id in [1, 2] {
            send_stdio(&mut stdin, id, "session/new", new.clone()).await;
            let refused: Value = read_until_stdio(&mut reader, reply(id)).await;
            assert!(
                refused["error"].to_string().contains("session not found"),
                "{attached}: {refused}"
            );
        }
    }
}

fn drift_attach(home: &std::path::Path, addr: &str, session: &str) -> Child {
    Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["acp", "--attach", addr, "--session", session])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// Variables reach the commands of the session they were given to, and are kept nowhere.
#[tokio::test]
async fn attach_env_is_for_one_session_and_is_never_written_down() {
    const TOKEN: &str = "s3cr3t-task-token";
    const REVERSED: &str = "nekot-ksat-t3rc3s";
    let home = tempfile::tempdir().unwrap();
    let mock = MockServer::start().await;
    let ask = tool_call_completion_body(
        "call-1",
        "shell_exec",
        r#"{"command":"printf 'got[%s][%s]' \"$MULTICA_TOKEN\" \"$NOT_NAMED\" | rev"}"#,
    );
    for turn in 0..2 {
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ask.clone()))
            .up_to_n_times(1)
            .with_priority(turn * 2 + 1)
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body("done")))
            .up_to_n_times(1)
            .with_priority(turn * 2 + 2)
            .mount(&mock)
            .await;
    }
    write_config(home.path(), &mock.uri());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let log = std::fs::File::create(home.path().join("daemon-stderr.log")).unwrap();
    let _daemon = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "trace", "acp", "--loop", "__e2e_none__", "--listen", &addr])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env_remove("MULTICA_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_for_port(&addr).await;

    // What one client's turn shows: with the variables, then without.
    for given in [true, false] {
        let own = tempfile::tempdir().unwrap();
        let mut bridge = Command::new(env!("CARGO_BIN_EXE_drift"));
        // Options before the command, as a launcher writes them.
        bridge.arg(format!("--attach={addr}"));
        if given {
            bridge.args(["--attach-env", "MULTICA_*"]);
        }
        let mut bridge = bridge
            .arg("acp")
            // The daemon's own home: variables go only over its socket.
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("MULTICA_TOKEN", TOKEN)
            .env("NOT_NAMED", "other")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = bridge.stdin.take().unwrap();
        let mut reader = BufReader::new(bridge.stdout.take().unwrap());
        let reply = |id: i64| move |v: &Value| (v["id"] == json!(id)).then(|| v.clone());
        send_stdio(&mut stdin, 1, "session/new", json!({"cwd": own.path(), "mcpServers": []}))
            .await;
        let new: Value = read_until_stdio(&mut reader, reply(1)).await;
        let session = new["result"]["sessionId"].as_str().unwrap().to_string();
        send_stdio(
            &mut stdin,
            2,
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]}),
        )
        .await;
        let mut seen = String::new();
        let _: Value = read_until_stdio(&mut reader, |v| {
            seen.push_str(&v.to_string());
            (v["id"] == json!(2)).then(|| v.clone())
        })
        .await;
        let want = if given { format!("][]{REVERSED}[tog") } else { "][][tog".to_string() };
        assert!(seen.contains(&want), "given {given}: {seen}");
        drop(stdin);
        assert!(exit_of(bridge).await.success());
    }

    let mut files = vec![home.path().to_path_buf()];
    let mut read = 0;
    while let Some(path) = files.pop() {
        if path.is_dir() {
            files.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        } else if let Ok(bytes) = std::fs::read(&path) {
            read += 1;
            assert!(!String::from_utf8_lossy(&bytes).contains(TOKEN), "{}", path.display());
        }
    }
    assert!(read > 3, "nothing was looked at");
}

/// Answers by the last message: a prompt starts the work it names, all else is just answered.
fn work(request: &wiremock::Request) -> ResponseTemplate {
    let body: Value = request.body_json().unwrap();
    let last = body["messages"].as_array().unwrap().last().unwrap();
    let text = last["content"].to_string();
    let command = text.split("RUN<").nth(1).and_then(|t| t.split('>').next());
    let answer = match command {
        Some(command) if last["role"] == "user" && !text.contains("delegate [") => {
            let (touch, name) = (command.split('|').next().unwrap(), command);
            let run = format!("touch {touch}.started; sleep 3; touch {touch}.finished");
            let (tool, args) = match name.split('|').nth(1).unwrap() {
                "turn" => ("shell_exec", json!({"command": run})),
                "background" => ("shell_exec", json!({"command": run, "background": true})),
                _ => ("delegate", json!({"prompt": format!("RUN<{touch}|turn>")})),
            };
            tool_call_completion_body("call-1", tool, &args.to_string())
        }
        _ => chat_completion_body("ok"),
    };
    ResponseTemplate::new(200).set_body_json(answer)
}

/// Killing the relay ends its session with all its work, as killing `drift acp` would, even
/// while another client watches; one that was open elsewhere first goes on.
#[tokio::test]
async fn a_session_ends_with_the_attached_client_that_launched_it() {
    let home = tempfile::tempdir().unwrap();
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(work)
        .mount(&mock)
        .await;
    write_config(home.path(), &mock.uri());
    std::fs::OpenOptions::new()
        .append(true)
        .open(home.path().join(".drift/config.yaml"))
        .and_then(|mut f| std::io::Write::write_all(&mut f, b"permissions:\n  mode: bypass\n"))
        .unwrap();
    let addr = format!("127.0.0.1:{}", free_port().await);
    // Saves its sessions, unlike the daemon of the other tests.
    let _daemon = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["acp", "--loop", "__e2e_none__", "--listen", &addr])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_for_ws_server(&addr).await;
    let cwd = home.path().to_str().unwrap().to_string();
    let reply = |id: i64| move |v: &Value| (v["id"] == json!(id)).then(|| v.clone());
    let open = |id: &str| json!({"sessionId": id, "cwd": cwd, "mcpServers": []});
    let prompt = |id: &str, text: String| json!({"sessionId": id, "prompt": [{"type": "text", "text": text}]});

    for (case, kind, watched, joined) in [
        ("alone", "background", false, false),
        ("overlap", "background", false, false),
        ("watched", "background", true, false),
        ("turn", "turn", true, false),
        ("delegate", "delegate", true, false),
        ("joined", "background", true, true),
    ] {
        let mut web = connect_ws(&addr).await;
        let mut relay = spawn_attach(home.path(), &addr, &[]);
        let mut stdin = relay.stdin.take().unwrap();
        let mut reader = BufReader::new(relay.stdout.take().unwrap());
        let new = json!({"cwd": cwd, "mcpServers": []});
        let session = if joined {
            let made = session_rpc(&mut web, 1, "session/new", new).await;
            let id = made["result"]["sessionId"].as_str().unwrap().to_string();
            send_stdio(&mut stdin, 1, "session/load", open(&id)).await;
            let loaded: Value = read_until_stdio(&mut reader, reply(1)).await;
            assert!(loaded["error"].is_null(), "{case}: {loaded}");
            id
        } else {
            send_stdio(&mut stdin, 1, "session/new", new).await;
            let made: Value = read_until_stdio(&mut reader, reply(1)).await;
            made["result"]["sessionId"].as_str().unwrap().to_string()
        };
        if watched && !joined {
            let loaded = session_rpc(&mut web, 1, "session/load", open(&session)).await;
            assert!(loaded["error"].is_null(), "{case}: {loaded}");
        }
        let mark = home.path().join(case);
        let text = format!("RUN<{}|{kind}>", mark.display());
        send_stdio(&mut stdin, 2, "session/prompt", prompt(&session, text)).await;
        let started = mark.with_extension("started");
        for _ in 0..200 {
            if started.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(started.exists(), "{case}: the command never ran");
        // The next one may come at once, before the work has stopped, or even before the daemon
        // has seen that the first is gone.
        let overlap = case == "overlap";
        if !overlap {
            relay.kill().await.unwrap();
        }
        let mut next = spawn_attach(home.path(), &addr, &[]);
        let mut stdin = next.stdin.take().unwrap();
        let mut reader = BufReader::new(next.stdout.take().unwrap());
        for (id, method, params) in [
            (1, "session/resume", open(&session)),
            (2, "session/prompt", prompt(&session, "hello".to_string())),
        ] {
            send_stdio(&mut stdin, id, method, params).await;
            let done: Value = read_until_stdio(&mut reader, reply(id)).await;
            assert!(done["error"].is_null(), "{case} {method}: {done}");
            if overlap && id == 1 {
                relay.kill().await.unwrap();
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
        assert_eq!(mark.with_extension("finished").exists(), joined, "{case}");
        next.kill().await.unwrap();

        // What was watching can go on with it, once it has closed.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let said = session_rpc(&mut web, 3, "session/prompt", prompt(&session, "hi".into())).await;
        assert_eq!(said["result"]["stopReason"], "end_turn", "{case}: {said}");
    }
}

/// Without the daemon's socket a token is not sent at all: whatever holds the port could be anyone.
#[cfg(unix)]
#[tokio::test]
async fn variables_are_never_sent_over_tcp() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let heard = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = vec![0; 4096];
        let n = stream.read(&mut bytes).await.unwrap_or(0);
        String::from_utf8_lossy(&bytes[..n]).into_owned()
    });
    let home = tempfile::tempdir().unwrap();
    let mut relay = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["acp", "--attach", &addr, "--attach-env", "MULTICA_*"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("MULTICA_TOKEN", "s3cr3t")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), relay.wait()).await;
    assert!(!status.expect("the relay went on").unwrap().success());
    assert!(!heard.is_finished(), "something was sent to the listener");
}

/// A request the daemon cannot read is logged by the protocol library, without the variables.
#[cfg(unix)]
#[tokio::test]
async fn a_malformed_request_does_not_put_variables_in_the_log() {
    const TOKEN: &str = "s3cr3t-in-a-bad-request";
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "http://127.0.0.1:1");
    let addr = format!("127.0.0.1:{}", free_port().await);
    let _daemon = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "trace", "acp", "--loop", "__e2e_none__", "--listen", &addr])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_for_port(&addr).await;
    let mut relay = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["acp", "--attach", &addr, "--attach-env", "MULTICA_*"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("MULTICA_TOKEN", TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = relay.stdin.take().unwrap();
    let mut reader = BufReader::new(relay.stdout.take().unwrap());
    // No `cwd`.
    send_stdio(&mut stdin, 1, "session/new", json!({"mcpServers": []})).await;
    let answer: Value =
        read_until_stdio(&mut reader, |v| (v["id"] == json!(1)).then(|| v.clone())).await;
    assert!(answer.get("error").is_some(), "{answer}");
    assert!(!answer.to_string().contains(TOKEN), "{answer}");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let log = std::fs::read_to_string(home.path().join(".drift/drift.log")).unwrap();
    assert!(log.contains("session/new"), "nothing was logged to look in");
    assert!(!log.contains(TOKEN));
}
