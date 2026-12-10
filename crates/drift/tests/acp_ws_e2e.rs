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
