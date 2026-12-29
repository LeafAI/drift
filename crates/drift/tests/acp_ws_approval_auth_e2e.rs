//! Owner isolation for approval broadcast, with two real logged-in users.
//!
//! Broadcasting a prompt to every connection of a session is only safe among
//! connections of the *same person*. If user B could be shown (or could answer)
//! user A's "run this shell command?" prompt, broadcast would be a privilege
//! escalation. These tests log two users in through the real HTTP login, attach
//! both to one session id, and check that only the owner is ever asked and only
//! the owner's answer counts.

use std::process::Stdio;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const READ_TIMEOUT: Duration = Duration::from_secs(20);
const FETCH_MARKER: &str = "APPROVAL_AUTH_E2E_BODY_55e0";

async fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    const LOW: u16 = 10_000;
    const SPAN: u16 = 20_000;
    static NEXT: AtomicU16 = AtomicU16::new(7_000);
    loop {
        let step = NEXT.fetch_add(1, Ordering::Relaxed);
        let offset = (std::process::id() as u16).wrapping_mul(97).wrapping_add(step) % SPAN;
        let port = LOW + offset;
        if TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            return port;
        }
    }
}

async fn hash(password: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["auth", "hash-password"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(format!("{password}\n").as_bytes()).await.unwrap();
    let out = child.wait_with_output().await.unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

async fn mock_llm() -> MockServer {
    let mock = MockServer::start().await;
    let url = format!("{}/fetched", mock.uri());
    Mock::given(method("GET"))
        .and(path("/fetched"))
        .respond_with(ResponseTemplate::new(200).set_body_string(FETCH_MARKER))
        .mount(&mock)
        .await;
    let done = json!({"id":"c","object":"chat.completion","created":0,"model":"m",
        "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant",
        "content":"DONE","tool_calls":null,"tool_call_id":null}}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
    let call = json!({"id":"c","object":"chat.completion","created":0,"model":"m",
        "choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant",
        "content":null,"tool_calls":[{"id":"call_x","type":"function",
        "function":{"name":"web_fetch","arguments":json!({"url":url}).to_string()}}]}}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains("call_x"))
        .respond_with(ResponseTemplate::new(200).set_body_json(done))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(call))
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

struct Rig {
    _home: TempDir,
    cwd: String,
    addr: String,
    mock: MockServer,
    _server: Child,
    options: Vec<String>,
}

fn serve(home: &std::path::Path, addr: &str, options: &[String]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--loop", "__e2e_none__"])
        .args(options)
        .args(["--listen", addr])
        .env("HOME", home)
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

impl Rig {
    async fn restart(&mut self) {
        self._server.kill().await.unwrap();
        self._server = serve(self._home.path(), &self.addr, &self.options);
        let url = format!("http://{}/status", self.addr);
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while reqwest::get(&url).await.is_err() {
            assert!(std::time::Instant::now() < deadline, "server never came back");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

async fn rig() -> Rig {
    rig_that(&["--no-session-persistence"]).await
}

async fn rig_that(options: &[&str]) -> Rig {
    let mock = mock_llm().await;
    let home = TempDir::new().unwrap();
    let (alice, mallory) = (hash("alice-pw").await, hash("mallory-pw").await);
    let dir = home.path().join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.yaml"),
        format!(
            "default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    \
             model: m\n    api_key: k\n    base_url: {}\npermissions:\n  mode: ask\n  allow: []\n  \
             deny: []\nweb:\n  auth:\n    users:\n      alice: \"{alice}\"\n      mallory: \"{mallory}\"\n    host_owners: [alice]\n",
            mock.uri()
        ),
    )
    .unwrap();
    let addr = format!("127.0.0.1:{}", free_port().await);
    let options: Vec<String> = options.iter().map(|o| o.to_string()).collect();
    let server = serve(home.path(), &addr, &options);
    let url = format!("http://{addr}/status");
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while reqwest::get(&url).await.is_err() {
        assert!(std::time::Instant::now() < deadline, "server never came up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Rig {
        cwd: home.path().to_str().unwrap().into(),
        _home: home,
        addr,
        mock,
        _server: server,
        options,
    }
}

async fn login(addr: &str, user: &str, pw: &str) -> String {
    let body = json!({"username":user,"password":pw}).to_string();
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(
        format!(
            "POST /auth/login HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\n\
             X-Drift-Csrf: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut buf = Vec::new();
    let _ = timeout(Duration::from_secs(10), s.read_to_end(&mut buf)).await;
    let text = String::from_utf8_lossy(&buf).into_owned();
    assert!(text.contains(" 200 "), "login failed: {text}");
    text.lines()
        .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
        .and_then(|l| l.split_once(':'))
        .map(|(_, v)| v.trim().split(';').next().unwrap().to_string())
        .expect("session cookie")
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn connect(addr: &str, cookie: &str) -> Ws {
    let mut req = format!("ws://{addr}/acp").into_client_request().unwrap();
    req.headers_mut().insert("Cookie", cookie.parse().unwrap());
    timeout(READ_TIMEOUT, tokio_tungstenite::connect_async(req))
        .await
        .expect("connect timed out")
        .expect("connect failed")
        .0
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::text(v.to_string())).await.unwrap();
}

async fn read_until<R>(ws: &mut Ws, mut pred: impl FnMut(&Value) -> Option<R>) -> R {
    timeout(READ_TIMEOUT, async {
        loop {
            if let Message::Text(t) = ws.next().await.expect("stream ended").expect("ws error")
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

async fn silent_for<R>(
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

fn permission_request(v: &Value) -> Option<(Value, Value)> {
    (v.get("method").and_then(Value::as_str) == Some("session/request_permission"))
        .then(|| (v["id"].clone(), v["params"].clone()))
}

async fn answer(ws: &mut Ws, id: Value, option: &str) {
    send(
        ws,
        json!({"jsonrpc":"2.0","id":id,
        "result":{"outcome":{"outcome":"selected","optionId":option}}}),
    )
    .await;
}

async fn create_session(ws: &mut Ws, cwd: &str) -> String {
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

async fn load(ws: &mut Ws, session: &str, cwd: &str) {
    send(
        ws,
        json!({"jsonrpc":"2.0","id":20,"method":"session/load",
        "params":{"sessionId":session,"cwd":cwd,"mcpServers":[]}}),
    )
    .await;
    read_until(ws, |v| (v.get("id") == Some(&json!(20))).then_some(())).await;
}

async fn prompt(ws: &mut Ws, session: &str) {
    send(
        ws,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
        "params":{"sessionId":session,"prompt":[{"type":"text","text":"fetch it"}]}}),
    )
    .await;
}

// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_users_connection_on_the_same_session_is_never_asked() {
    let r = rig().await;
    let (alice, mallory) =
        (login(&r.addr, "alice", "alice-pw").await, login(&r.addr, "mallory", "mallory-pw").await);

    let mut a = connect(&r.addr, &alice).await;
    initialize(&mut a).await;
    let session = create_session(&mut a, &r.cwd).await;

    // Mallory attaches to alice's session id.
    let mut m = connect(&r.addr, &mallory).await;
    initialize(&mut m).await;
    load(&mut m, &session, &r.cwd).await;

    prompt(&mut a, &session).await;
    read_until(&mut a, permission_request).await;
    let seen = silent_for(&mut m, Duration::from_secs(2), permission_request).await;
    assert!(seen.is_none(), "alice's approval prompt was shown to mallory: {seen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_users_forged_answer_does_not_approve_the_call() {
    let r = rig().await;
    let (alice, mallory) =
        (login(&r.addr, "alice", "alice-pw").await, login(&r.addr, "mallory", "mallory-pw").await);
    let mut a = connect(&r.addr, &alice).await;
    initialize(&mut a).await;
    let session = create_session(&mut a, &r.cwd).await;
    let mut m = connect(&r.addr, &mallory).await;
    initialize(&mut m).await;
    load(&mut m, &session, &r.cwd).await;

    prompt(&mut a, &session).await;
    let (a_req_id, _) = read_until(&mut a, permission_request).await;

    // Mallory never saw the request, but can guess JSON-RPC ids: the server's
    // outgoing request ids are small integers. Try a spread of them.
    for guess in 0..40 {
        answer(&mut m, json!(guess), "allow-once").await;
    }
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(fetch_hits(&r.mock).await, 0, "a guessed answer from another user ran the call");

    // The real owner can still decide, and the call then runs exactly once.
    answer(&mut a, a_req_id, "allow-once").await;
    read_until(&mut a, |v| (v.get("id") == Some(&json!(3))).then_some(())).await;
    assert_eq!(fetch_hits(&r.mock).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_second_connection_is_asked_and_can_answer() {
    let r = rig().await;
    let alice = login(&r.addr, "alice", "alice-pw").await;
    let mut a1 = connect(&r.addr, &alice).await;
    initialize(&mut a1).await;
    let session = create_session(&mut a1, &r.cwd).await;
    // The same user, a second device -- the case broadcast exists for.
    let mut a2 = connect(&r.addr, &alice).await;
    initialize(&mut a2).await;
    load(&mut a2, &session, &r.cwd).await;

    prompt(&mut a1, &session).await;
    read_until(&mut a1, permission_request).await;
    let (req_id, _) = read_until(&mut a2, permission_request).await;
    answer(&mut a2, req_id, "allow-once").await;
    read_until(&mut a1, |v| (v.get("id") == Some(&json!(3))).then_some(())).await;
    assert_eq!(fetch_hits(&r.mock).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_belongs_to_its_creator_even_if_someone_else_attaches_first() {
    let r = rig().await;
    let (alice, mallory) =
        (login(&r.addr, "alice", "alice-pw").await, login(&r.addr, "mallory", "mallory-pw").await);
    let mut a = connect(&r.addr, &alice).await;
    initialize(&mut a).await;
    let session = create_session(&mut a, &r.cwd).await;

    // Mallory attaches in the gap before alice has prompted anything. If the
    // first connection to attach claimed the session, mallory would own it now.
    let mut m = connect(&r.addr, &mallory).await;
    initialize(&mut m).await;
    load(&mut m, &session, &r.cwd).await;

    prompt(&mut a, &session).await;
    let (a_req_id, _) = read_until(&mut a, permission_request).await;
    assert!(
        silent_for(&mut m, Duration::from_secs(1), permission_request).await.is_none(),
        "mallory claimed alice's session by attaching first"
    );
    answer(&mut a, a_req_id, "allow-once").await;
    read_until(&mut a, |v| (v.get("id") == Some(&json!(3))).then_some(())).await;
    assert_eq!(fetch_hits(&r.mock).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_attachment_checks_owner_and_does_not_join_pending_approvals() {
    let r = rig().await;
    let (alice, mallory) =
        (login(&r.addr, "alice", "alice-pw").await, login(&r.addr, "mallory", "mallory-pw").await);
    let mut a = connect(&r.addr, &alice).await;
    initialize(&mut a).await;
    let session = create_session(&mut a, &r.cwd).await;
    send(&mut a,json!({"jsonrpc":"2.0","id":21,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"/peer allow"}]}})).await;
    read_until(&mut a, |v| (v.get("id") == Some(&json!(21))).then_some(())).await;

    let mut observer = connect(&r.addr, &alice).await;
    initialize(&mut observer).await;
    let mut foreign = connect(&r.addr, &mallory).await;
    initialize(&mut foreign).await;

    prompt(&mut a, &session).await;
    let (req_id, _) = read_until(&mut a, permission_request).await;
    send(
        &mut foreign,
        json!({"jsonrpc":"2.0","id":22,"method":"_cc.leafai/session/attach",
        "params":{"sessionId":session}}),
    )
    .await;
    let result =
        read_until(&mut foreign, |v| (v.get("id") == Some(&json!(22))).then(|| v.clone())).await;
    assert!(result.get("error").is_some(), "foreign observer joined session: {result}");
    send(
        &mut observer,
        json!({"jsonrpc":"2.0","id":23,"method":"_cc.leafai/session/attach",
        "params":{"sessionId":session}}),
    )
    .await;
    let result =
        read_until(&mut observer, |v| (v.get("id") == Some(&json!(23))).then(|| v.clone())).await;
    assert_eq!(result["result"]["attached"], true);
    assert_eq!(result["result"]["running"], true);
    assert!(
        silent_for(&mut observer, Duration::from_millis(400), permission_request).await.is_none(),
        "attach-only observer was offered an approval"
    );
    send(
        &mut observer,
        json!({"jsonrpc":"2.0","id":24,"method":"_cc.leafai/session/detach",
        "params":{"sessionId":session}}),
    )
    .await;
    let result =
        read_until(&mut observer, |v| (v.get("id") == Some(&json!(24))).then(|| v.clone())).await;
    assert_eq!(result["result"]["detached"], true);
    assert_eq!(result["result"]["running"], true);
    assert_eq!(fetch_hits(&r.mock).await, 0);
    answer(&mut a, req_id, "allow-once").await;
    read_until(&mut a, |v| (v.get("id") == Some(&json!(3))).then_some(())).await;
    assert_eq!(fetch_hits(&r.mock).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logout_revokes_web_work_even_after_the_initiating_socket_closed() {
    let r = rig().await;
    let cookie = login(&r.addr, "alice", "alice-pw").await;
    let mut a = connect(&r.addr, &cookie).await;
    initialize(&mut a).await;
    let session = create_session(&mut a, &r.cwd).await;
    send(
        &mut a,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
        "params":{"sessionId":session,"_meta":{"cc.leafai/keepRunning":true},
        "prompt":[{"type":"text","text":"fetch it"}]}}),
    )
    .await;
    read_until(&mut a, permission_request).await;
    drop(a);
    let mut b = connect(&r.addr, &cookie).await;
    initialize(&mut b).await;
    load(&mut b, &session, &r.cwd).await;
    read_until(&mut b, permission_request).await;
    drop(b);
    let origin = format!("http://{}", r.addr);
    let response = reqwest::Client::new()
        .post(format!("{origin}/auth/logout"))
        .header("Origin", &origin)
        .header("X-Drift-Csrf", "1")
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let fresh = login(&r.addr, "alice", "alice-pw").await;
    let mut c = connect(&r.addr, &fresh).await;
    initialize(&mut c).await;
    send(
        &mut c,
        json!({"jsonrpc":"2.0","id":4,"method":"session/list",
        "params":{"_meta":{"cc.leafai/sessionPoll":true}}}),
    )
    .await;
    let list =
        read_until(&mut c, |v| (v["id"] == 4).then(|| v["result"]["sessions"].clone())).await;
    let row = list.as_array().unwrap().iter().find(|s| s["sessionId"] == session).unwrap();
    assert_eq!(row["_meta"]["running"], false);
    assert_eq!(fetch_hits(&r.mock).await, 0);
}

/// `drift acp --attach` needs no login on the daemon's own machine, and its session is the web
/// user's: seen, watched and used in the browser, by that user only.
#[cfg(unix)]
#[tokio::test]
async fn an_attached_session_needs_no_login_and_is_shared_with_its_web_user() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let r = rig().await;
    let port = r.addr.rsplit(':').next().unwrap();
    let run = r._home.path().join(".drift/run");
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&run), mode(&run.join(format!("acp-{port}.sock")))), (0o700, 0o600));

    let attach = |home: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_drift"))
            .args(["--stream", "--attach", &r.addr, "--attach-env", "MULTICA_*", "acp"])
            .env("HOME", home)
            .env("MULTICA_TOKEN", "t")
            .env_remove("DRIFT_ATTACH_SECRET")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    // The port still wants a login.
    let elsewhere = tempfile::tempdir().unwrap();
    let mut refused = attach(elsewhere.path());
    assert!(!timeout(READ_TIMEOUT, refused.wait()).await.unwrap().unwrap().success());

    let mut relay = attach(r._home.path());
    let mut stdin = relay.stdin.take().unwrap();
    let mut lines = BufReader::new(relay.stdout.take().unwrap()).lines();
    for (id, method, params) in [
        (1, "initialize", json!({"protocolVersion": 1, "clientCapabilities": {}})),
        (2, "session/new", json!({"cwd": r.cwd, "mcpServers": []})),
    ] {
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        stdin.write_all(format!("{line}\n").as_bytes()).await.unwrap();
    }
    let next = async |lines: &mut tokio::io::Lines<_>| -> Value {
        let line = timeout(READ_TIMEOUT, lines.next_line()).await.expect("no line").unwrap();
        serde_json::from_str(&line.expect("the relay ended")).unwrap()
    };
    let session = loop {
        let v = next(&mut lines).await;
        assert!(v.get("error").is_none(), "{v}");
        if v["id"] == json!(2) {
            break v["result"]["sessionId"].as_str().unwrap().to_string();
        }
    };

    for (user, password, theirs) in [("alice", "alice-pw", true), ("mallory", "mallory-pw", false)]
    {
        let mut web = connect(&r.addr, &login(&r.addr, user, password).await).await;
        initialize(&mut web).await;
        let ask = |id: i64, method: &str, params: Value| json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        send(&mut web, ask(50, "session/list", json!({}))).await;
        let listed = read_until(&mut web, |v| (v["id"] == json!(50)).then(|| v.clone())).await;
        assert_eq!(listed["result"].to_string().contains(&session), theirs, "{user}: {listed}");
        let open = json!({"sessionId": session, "cwd": r.cwd, "mcpServers": []});
        send(&mut web, ask(51, "session/load", open)).await;
        let loaded = read_until(&mut web, |v| (v["id"] == json!(51)).then(|| v.clone())).await;
        assert_eq!(loaded.get("error").is_none(), theirs, "{user}: {loaded}");
        if theirs {
            // What is said in the browser is seen by the attached client.
            send(&mut web, ask(52, "session/prompt", json!({
                "sessionId": session, "prompt": [{"type": "text", "text": "from the browser"}]
            }))).await;
            loop {
                let v = next(&mut lines).await;
                if v["method"] == "session/update"
                    && v["params"]["sessionId"] == json!(session)
                    && v["params"]["update"]["sessionUpdate"] != "available_commands_update"
                {
                    break;
                }
            }
        }
    }
}

/// Who a session belongs to is saved with it: closing it, or a new daemon, does not give it away.
#[tokio::test]
async fn a_saved_session_stays_its_owners() {
    let mut r = rig_that(&[]).await;
    let ask = |id: i64, method: &str, params: Value| json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    let answer = async |ws: &mut Ws, id: i64| {
        read_until(ws, |v| (v["id"] == json!(id)).then(|| v.clone())).await
    };
    let mut alice = connect(&r.addr, &login(&r.addr, "alice", "alice-pw").await).await;
    initialize(&mut alice).await;
    let session = create_session(&mut alice, &r.cwd).await;
    let open = json!({"sessionId": session, "cwd": r.cwd, "mcpServers": []});
    send(&mut alice, ask(60, "session/close", json!({"sessionId": session}))).await;
    assert!(answer(&mut alice, 60).await.get("error").is_none());

    for restarted in [false, true] {
        if restarted {
            r.restart().await;
        }
        let mut mallory = connect(&r.addr, &login(&r.addr, "mallory", "mallory-pw").await).await;
        initialize(&mut mallory).await;
        send(&mut mallory, ask(61, "session/list", json!({}))).await;
        let listed = answer(&mut mallory, 61).await;
        assert!(!listed["result"].to_string().contains(&session), "{restarted}: {listed}");
        for (id, method) in [(62, "session/load"), (63, "session/resume"), (64, "session/delete")] {
            send(&mut mallory, ask(id, method, open.clone())).await;
            let refused = answer(&mut mallory, id).await;
            assert!(refused.get("error").is_some(), "{restarted} {method}: {refused}");
        }
    }
    let mut alice = connect(&r.addr, &login(&r.addr, "alice", "alice-pw").await).await;
    initialize(&mut alice).await;
    send(&mut alice, ask(65, "session/load", open)).await;
    let loaded = answer(&mut alice, 65).await;
    assert!(loaded.get("error").is_none(), "{loaded}");
}
