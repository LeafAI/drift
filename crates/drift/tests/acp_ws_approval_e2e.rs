//! Binary-level end-to-end tests for approval broadcast.
//!
//! A real `drift acp --listen` process, a mock LLM that asks for a tool call
//! requiring permission, and two real WebSocket clients attached to the same
//! session. These prove the prompt reaches *every* connection, that exactly one
//! answer decides it, that the others are told it was settled, and that a
//! connection that arrives mid-prompt is shown it -- over the actual wire, not
//! just inside the broker.

use std::process::Stdio;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const READ_TIMEOUT: Duration = Duration::from_secs(20);
const FINAL_REPLY: &str = "APPROVAL_E2E_FINAL_REPLY_7c1d";
const FETCH_MARKER: &str = "APPROVAL_E2E_FETCHED_BODY_91ab";

/// Hands out a port that is unique within this process and below the OS
/// ephemeral range, WITHOUT ever holding a listening socket.
///
/// Probing by binding a listener and dropping it is racy: on macOS a parallel
/// test that spawns a `drift` child in between hands the child a copy of the
/// probe socket, which then keeps the port in LISTEN after the probe is
/// dropped. A refused connect needs no listener and leaks nothing.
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

fn chat_completion_body(content: &str) -> Value {
    json!({
        "id": "chatcmpl-approval", "object": "chat.completion", "created": 0,
        "model": "gpt-4o-mini",
        "choices": [{ "index": 0, "finish_reason": "stop",
            "message": { "role": "assistant", "content": content,
                         "tool_calls": null, "tool_call_id": null } }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
    })
}

fn tool_call_body(call_id: &str, tool: &str, arguments: &str) -> Value {
    json!({
        "id": "chatcmpl-approval-tc", "object": "chat.completion", "created": 0,
        "model": "gpt-4o-mini",
        "choices": [{ "index": 0, "finish_reason": "tool_calls",
            "message": { "role": "assistant", "content": null,
                "tool_calls": [{ "id": call_id, "type": "function",
                                 "function": { "name": tool, "arguments": arguments } }] } }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
    })
}

/// A mock LLM whose first reply is a `web_fetch` call (a permission gap in
/// `ask` mode) and whose reply to the tool result is the final text. Returns
/// the server and how many times the fetch target was actually hit.
async fn mock_llm() -> MockServer {
    let mock = MockServer::start().await;
    let url = format!("{}/fetched", mock.uri());
    Mock::given(method("GET"))
        .and(path("/fetched"))
        .respond_with(ResponseTemplate::new(200).set_body_string(FETCH_MARKER))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_fetch_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body(FINAL_REPLY)))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_body(
            "call_fetch_1",
            "web_fetch",
            &json!({ "url": url }).to_string(),
        )))
        .mount(&mock)
        .await;
    mock
}

async fn fetch_hits(mock: &MockServer) -> usize {
    mock.received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.method.as_str() == "GET" && r.url.path() == "/fetched")
        .count()
}

fn write_config(home: &std::path::Path, base_url: &str, mode: &str, extra_permissions: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    \
         model: gpt-4o-mini\n    api_key: test-key\n    base_url: {base_url}\n\
         permissions:\n  mode: {mode}\n  allow: []\n  deny: []\n{extra_permissions}"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

fn spawn_drift(home: &std::path::Path, addr: &str) -> Child {
    Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--no-session-persistence", "--loop", "__e2e_none__"])
        .args(["--listen", addr])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift")
}

async fn wait_ready(addr: &str) {
    let url = format!("http://{addr}/status");
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while reqwest::get(&url).await.is_err() {
        assert!(std::time::Instant::now() < deadline, "drift never came up at {addr}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn connect(addr: &str) -> Ws {
    let (ws, _) =
        timeout(READ_TIMEOUT, tokio_tungstenite::connect_async(format!("ws://{addr}/acp")))
            .await
            .expect("connect timed out")
            .expect("connect failed");
    ws
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::text(v.to_string())).await.expect("send failed");
}

/// Reads frames until `pred` yields a value.
async fn read_until<R>(ws: &mut Ws, mut pred: impl FnMut(&Value) -> Option<R>) -> R {
    timeout(READ_TIMEOUT, async {
        loop {
            let msg = ws.next().await.expect("stream ended").expect("ws error");
            if let Message::Text(t) = msg
                && let Ok(v) = serde_json::from_str::<Value>(&t)
                && let Some(found) = pred(&v)
            {
                return found;
            }
        }
    })
    .await
    .expect("timed out waiting for a message")
}

/// Like `read_until` but gives up quietly after `window`, for asserting that
/// something does NOT arrive.
async fn never_within<R>(
    ws: &mut Ws,
    window: Duration,
    mut pred: impl FnMut(&Value) -> Option<R>,
) -> Option<R> {
    timeout(window, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&t)
                        && let Some(found) = pred(&v)
                    {
                        return found;
                    }
                }
                Some(Ok(_)) => {}
                _ => std::future::pending::<()>().await,
            }
        }
    })
    .await
    .ok()
}

async fn initialize(ws: &mut Ws) {
    send(
        ws,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"protocolVersion":1,"clientCapabilities":{}}}),
    )
    .await;
    read_until(ws, |v| (v.get("id") == Some(&json!(1))).then_some(())).await;
}

async fn new_session(ws: &mut Ws, cwd: &str) -> String {
    send(
        ws,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new",
        "params":{"cwd":cwd,"mcpServers":[]}}),
    )
    .await;
    read_until(ws, |v| {
        (v.get("id") == Some(&json!(2)))
            .then(|| v["result"]["sessionId"].as_str().map(String::from))?
    })
    .await
}

async fn load_session(ws: &mut Ws, session: &str, cwd: &str) {
    send(
        ws,
        json!({"jsonrpc":"2.0","id":20,"method":"session/load",
        "params":{"sessionId":session,"cwd":cwd,"mcpServers":[]}}),
    )
    .await;
    read_until(ws, |v| (v.get("id") == Some(&json!(20))).then_some(())).await;
}

async fn prompt(ws: &mut Ws, session: &str, id: i64) {
    send(
        ws,
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt",
        "params":{"sessionId":session,"prompt":[{"type":"text","text":"fetch it"}]}}),
    )
    .await;
}

/// A server-initiated `session/request_permission`: (request id, params).
fn permission_request(v: &Value) -> Option<(Value, Value)> {
    (v.get("method").and_then(Value::as_str) == Some("session/request_permission"))
        .then(|| (v["id"].clone(), v["params"].clone()))
}

/// The `permissionResolved` object of a `session/update`, if it is one.
fn resolved_notice(v: &Value) -> Option<Value> {
    (v.get("method").and_then(Value::as_str) == Some("session/update"))
        .then(|| v["params"]["_meta"]["permissionResolved"].clone())
        .filter(|r| r.is_object())
}

async fn answer(ws: &mut Ws, request_id: Value, option: &str) {
    send(
        ws,
        json!({"jsonrpc":"2.0","id":request_id,
        "result":{"outcome":{"outcome":"selected","optionId":option}}}),
    )
    .await;
}

struct Rig {
    _home: TempDir,
    cwd: String,
    addr: String,
    mock: MockServer,
    _server: Child,
}

async fn rig(extra_permissions: &str) -> Rig {
    rig_in_mode("ask", extra_permissions).await
}

async fn rig_in_mode(mode: &str, extra_permissions: &str) -> Rig {
    let mock = mock_llm().await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &mock.uri(), mode, extra_permissions);
    let addr = format!("127.0.0.1:{}", free_port().await);
    let server = spawn_drift(home.path(), &addr);
    wait_ready(&addr).await;
    Rig { cwd: home.path().to_str().unwrap().to_string(), _home: home, addr, mock, _server: server }
}

// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_connections_are_asked_and_the_second_ones_answer_decides() {
    let r = rig("").await;

    let mut a = connect(&r.addr).await;
    initialize(&mut a).await;
    let session = new_session(&mut a, &r.cwd).await;
    let mut b = connect(&r.addr).await;
    initialize(&mut b).await;
    load_session(&mut b, &session, &r.cwd).await;

    prompt(&mut a, &session, 3).await;

    // Both connections are shown the same question...
    let (a_req_id, a_params) = read_until(&mut a, permission_request).await;
    let (b_req_id, b_params) = read_until(&mut b, permission_request).await;
    let approval = a_params["_meta"]["approvalId"].as_str().expect("approvalId in _meta");
    assert_eq!(
        b_params["_meta"]["approvalId"].as_str(),
        Some(approval),
        "one approval, two copies"
    );
    assert_eq!(fetch_hits(&r.mock).await, 0, "nothing may run before somebody answers");

    // ...and B, the connection that did NOT start the turn, answers it.
    answer(&mut b, b_req_id, "allow-once").await;

    // The turn that A started completes: the tool ran, the model replied. While
    // waiting for that, record the notice A must receive about its own dialog.
    let mut notice = None;
    let stop = read_until(&mut a, |v| {
        if let Some(n) = resolved_notice(v) {
            notice = Some(n);
        }
        (v.get("id") == Some(&json!(3))).then(|| v["result"]["stopReason"].clone())
    })
    .await;
    assert_eq!(stop, json!("end_turn"));
    assert_eq!(fetch_hits(&r.mock).await, 1, "the approved call must have run exactly once");

    // A never answered, yet is told its dialog is moot -- by whom and how.
    let _ = a_req_id;
    let n = notice.expect("A must be told its prompt was settled by B");
    assert_eq!(n["approvalId"].as_str(), Some(approval));
    assert_eq!(n["outcome"], "answered");
    assert_eq!(n["optionId"], "allow-once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_loser_is_told_which_approval_was_settled_and_how() {
    let r = rig("").await;
    let mut a = connect(&r.addr).await;
    initialize(&mut a).await;
    let session = new_session(&mut a, &r.cwd).await;
    let mut b = connect(&r.addr).await;
    initialize(&mut b).await;
    load_session(&mut b, &session, &r.cwd).await;

    prompt(&mut a, &session, 3).await;
    let (_, a_params) = read_until(&mut a, permission_request).await;
    let (b_req_id, _) = read_until(&mut b, permission_request).await;
    let approval = a_params["_meta"]["approvalId"].as_str().unwrap().to_string();

    answer(&mut b, b_req_id, "reject-once").await;

    // Collect everything A sees until its turn ends; the notice must be there.
    let mut notice = None;
    let stop = read_until(&mut a, |v| {
        if let Some(n) = resolved_notice(v) {
            notice = Some(n);
        }
        (v.get("id") == Some(&json!(3))).then(|| v["result"]["stopReason"].clone())
    })
    .await;
    assert_eq!(stop, json!("end_turn"));
    let n = notice.expect("A must be told its prompt was settled by someone else");
    assert_eq!(n["approvalId"].as_str(), Some(approval.as_str()));
    assert_eq!(n["outcome"], "answered");
    assert_eq!(n["optionId"], "reject-once");
    assert_eq!(fetch_hits(&r.mock).await, 0, "a rejection must stop the call from running");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_answer_after_the_decision_does_nothing() {
    let r = rig("").await;
    let mut a = connect(&r.addr).await;
    initialize(&mut a).await;
    let session = new_session(&mut a, &r.cwd).await;
    let mut b = connect(&r.addr).await;
    initialize(&mut b).await;
    load_session(&mut b, &session, &r.cwd).await;

    prompt(&mut a, &session, 3).await;
    let (a_req_id, _) = read_until(&mut a, permission_request).await;
    let (b_req_id, _) = read_until(&mut b, permission_request).await;

    answer(&mut b, b_req_id, "reject-once").await;
    // Two sockets have no ordering between them, so "A answers a moment later"
    // is only true once A has been told the decision was made. Wait for that
    // notice, *then* answer the opposite: this is a genuinely late answer.
    read_until(&mut a, resolved_notice).await;
    answer(&mut a, a_req_id, "allow-once").await;

    read_until(&mut a, |v| (v.get("id") == Some(&json!(3))).then_some(())).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fetch_hits(&r.mock).await, 0, "a late opposite answer must not undo the decision");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_the_turn_closes_the_dialog_on_every_connection() {
    let r = rig("").await;
    let mut a = connect(&r.addr).await;
    initialize(&mut a).await;
    let session = new_session(&mut a, &r.cwd).await;
    let mut b = connect(&r.addr).await;
    initialize(&mut b).await;
    load_session(&mut b, &session, &r.cwd).await;

    prompt(&mut a, &session, 3).await;
    let (_, a_params) = read_until(&mut a, permission_request).await;
    read_until(&mut b, permission_request).await;
    let approval = a_params["_meta"]["approvalId"].as_str().unwrap().to_string();

    send(&mut a, json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}))
        .await;

    let notice = read_until(&mut b, resolved_notice).await;
    assert_eq!(notice["approvalId"].as_str(), Some(approval.as_str()));
    assert_eq!(notice["outcome"], "cancelled");
    assert_eq!(fetch_hits(&r.mock).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_that_attaches_while_a_prompt_is_open_is_shown_it() {
    let r = rig("").await;
    let mut a = connect(&r.addr).await;
    initialize(&mut a).await;
    let session = new_session(&mut a, &r.cwd).await;
    prompt(&mut a, &session, 3).await;
    let (_, a_params) = read_until(&mut a, permission_request).await;
    let approval = a_params["_meta"]["approvalId"].as_str().unwrap().to_string();

    // A second tab (or a reloaded page) attaches only now.
    let mut late = connect(&r.addr).await;
    initialize(&mut late).await;
    load_session(&mut late, &session, &r.cwd).await;
    let (late_req_id, late_params) = read_until(&mut late, permission_request).await;
    assert_eq!(late_params["_meta"]["approvalId"].as_str(), Some(approval.as_str()));

    answer(&mut late, late_req_id, "allow-once").await;
    let stop = read_until(&mut a, |v| {
        (v.get("id") == Some(&json!(3))).then(|| v["result"]["stopReason"].clone())
    })
    .await;
    assert_eq!(stop, json!("end_turn"));
    assert_eq!(fetch_hits(&r.mock).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tab_reloading_mid_prompt_gets_the_question_back() {
    let r = rig("").await;
    let mut a = connect(&r.addr).await;
    initialize(&mut a).await;
    let session = new_session(&mut a, &r.cwd).await;
    let mut b = connect(&r.addr).await;
    initialize(&mut b).await;
    load_session(&mut b, &session, &r.cwd).await;
    prompt(&mut a, &session, 3).await;
    read_until(&mut a, permission_request).await;
    read_until(&mut b, permission_request).await;

    // B's page is reloaded: its socket drops and a new one attaches.
    drop(b);
    let mut b2 = connect(&r.addr).await;
    initialize(&mut b2).await;
    load_session(&mut b2, &session, &r.cwd).await;
    let (req_id, _) = read_until(&mut b2, permission_request).await;

    answer(&mut b2, req_id, "allow-once").await;
    let stop = read_until(&mut a, |v| {
        (v.get("id") == Some(&json!(3))).then(|| v["result"]["stopReason"].clone())
    })
    .await;
    assert_eq!(stop, json!("end_turn"));
    assert_eq!(fetch_hits(&r.mock).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_observer_does_not_deny_while_the_driver_can_still_answer() {
    let r = rig("").await;
    let mut a = connect(&r.addr).await;
    initialize(&mut a).await;
    let session = new_session(&mut a, &r.cwd).await;
    let mut b = connect(&r.addr).await;
    initialize(&mut b).await;
    load_session(&mut b, &session, &r.cwd).await;
    prompt(&mut a, &session, 3).await;
    let (a_req_id, _) = read_until(&mut a, permission_request).await;
    read_until(&mut b, permission_request).await;

    // Before broadcast, a prompt was bound to exactly one connection, so that
    // connection failing resolved the prompt as a rejection. Now B -- shown the
    // same prompt -- dies without answering. That must not deny the call: A can
    // still decide.
    drop(b);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(fetch_hits(&r.mock).await, 0, "B's disappearance must not have denied the call");

    answer(&mut a, a_req_id, "allow-once").await;
    let stop = read_until(&mut a, |v| {
        (v.get("id") == Some(&json!(3))).then(|| v["result"]["stopReason"].clone())
    })
    .await;
    assert_eq!(stop, json!("end_turn"));
    assert_eq!(fetch_hits(&r.mock).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_turn_ends_with_the_connection_that_started_it_and_its_prompts_are_withdrawn() {
    // Pins down a boundary rather than a feature: a turn belongs to the
    // connection that sent `session/prompt`. If that connection goes away the
    // turn is cancelled, and the other connections are told the prompt is moot
    // instead of being left with a dialog that can never be honoured.
    let r = rig("").await;
    let mut a = connect(&r.addr).await;
    initialize(&mut a).await;
    let session = new_session(&mut a, &r.cwd).await;
    let mut b = connect(&r.addr).await;
    initialize(&mut b).await;
    load_session(&mut b, &session, &r.cwd).await;
    prompt(&mut a, &session, 3).await;
    read_until(&mut a, permission_request).await;
    read_until(&mut b, permission_request).await;

    drop(a);
    let notice = read_until(&mut b, resolved_notice).await;
    assert_eq!(notice["outcome"], "cancelled");
    assert_eq!(fetch_hits(&r.mock).await, 0, "a cancelled turn must not run its pending call");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grace_zero_denies_when_the_only_connection_goes_away() {
    // `approval_grace_seconds: 0` restores "nobody left means deny now".
    let r = rig("  approval_grace_seconds: 0\n").await;
    let mut a = connect(&r.addr).await;
    initialize(&mut a).await;
    let session = new_session(&mut a, &r.cwd).await;
    prompt(&mut a, &session, 3).await;
    read_until(&mut a, permission_request).await;
    drop(a);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(fetch_hits(&r.mock).await, 0, "a denied call must not run");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_single_connection_still_works_exactly_as_before() {
    let r = rig("").await;
    let mut a = connect(&r.addr).await;
    initialize(&mut a).await;
    let session = new_session(&mut a, &r.cwd).await;
    prompt(&mut a, &session, 3).await;
    let (req_id, params) = read_until(&mut a, permission_request).await;
    let ids: Vec<&str> = params["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["optionId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["allow-once", "allow-always", "reject-once", "reject-always"]);
    answer(&mut a, req_id, "allow-once").await;
    let stop = read_until(&mut a, |v| {
        (v.get("id") == Some(&json!(3))).then(|| v["result"]["stopReason"].clone())
    })
    .await;
    assert_eq!(stop, json!("end_turn"));
    assert_eq!(fetch_hits(&r.mock).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn under_auto_approve_the_prompt_is_a_notice_that_is_not_replayed_to_latecomers() {
    // `auto_approve` lets the call run at once and only *tells* the client. A
    // connection that attaches afterwards must not be shown that notice as an
    // open question: the call has long since run, and answering it would mean
    // nothing.
    let r = rig_in_mode("auto_approve", "").await;
    let mut a = connect(&r.addr).await;
    initialize(&mut a).await;
    let session = new_session(&mut a, &r.cwd).await;
    prompt(&mut a, &session, 3).await;

    // The notice reaches the connected client, which never answers it...
    read_until(&mut a, permission_request).await;
    // ...and the call runs anyway, without waiting for any answer.
    let stop = read_until(&mut a, |v| {
        (v.get("id") == Some(&json!(3))).then(|| v["result"]["stopReason"].clone())
    })
    .await;
    assert_eq!(stop, json!("end_turn"));
    assert_eq!(fetch_hits(&r.mock).await, 1, "auto_approve must not wait for an answer");

    let mut late = connect(&r.addr).await;
    initialize(&mut late).await;
    load_session(&mut late, &session, &r.cwd).await;
    let replayed = never_within(&mut late, Duration::from_secs(2), permission_request).await;
    assert!(replayed.is_none(), "a finished auto-approved call was re-presented as a question");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_turn_waits_for_the_reconnected_owner_to_approve() {
    let r = rig("  approval_grace_seconds: 30\n").await;
    let mut a = connect(&r.addr).await;
    initialize(&mut a).await;
    let session = new_session(&mut a, &r.cwd).await;
    send(
        &mut a,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
        "params":{"sessionId":session,"_meta":{"cc.leafai/keepRunning":true},
        "prompt":[{"type":"text","text":"fetch it"}]}}),
    )
    .await;
    let (_, first) = read_until(&mut a, permission_request).await;
    drop(a);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut b = connect(&r.addr).await;
    initialize(&mut b).await;
    load_session(&mut b, &session, &r.cwd).await;
    let (request, second) = read_until(&mut b, permission_request).await;
    assert_eq!(first["_meta"]["approvalId"], second["_meta"]["approvalId"]);
    assert_eq!(fetch_hits(&r.mock).await, 0);
    answer(&mut b, request, "allow-once").await;
    read_until(&mut b, |v| v.to_string().contains(FINAL_REPLY).then_some(())).await;
    assert_eq!(fetch_hits(&r.mock).await, 1);
}
