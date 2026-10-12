//! End to end, all real processes: a `drift supervisor`, a `drift worker` per user, and browsers
//! that log in with a cookie and speak ACP over WebSocket. A mock model stands behind each worker.
//!
//! This is the deployment in miniature, and the place the properties that matter are proved on
//! the wire: a logged-in user reaches *their own* agent and nobody else's; a user without a worker
//! gets a refusal rather than someone else's agent; a rotated or removed secret stops working.
//!
//! Workers run with `--confinement off` (the machine running the tests may be unable to confine);
//! confinement is proved by `worker_e2e.rs` and `drift-confine`'s own suite.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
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
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const WAIT: Duration = Duration::from_secs(30);
const POLICY: &str = "disabled_tools: [delegate, delegation_check]\npermitted_modes: [enforce, plan]\n\
                      disable_shell_escape: true\n";

/// A port nothing is listening on, found without holding a socket (see `acp_ws_e2e.rs` for why).
async fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(0);
    loop {
        let step = NEXT.fetch_add(1, Ordering::Relaxed);
        let port =
            20_000 + ((std::process::id() as u16).wrapping_mul(97).wrapping_add(step)) % 20_000;
        if TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            return port;
        }
    }
}

fn drift() -> Command {
    Command::new(env!("CARGO_BIN_EXE_drift"))
}

async fn hash_with_cli(password: &str) -> String {
    let mut child = drift()
        .args(["auth", "hash-password"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn hash-password");
    child.stdin.take().unwrap().write_all(format!("{password}\n").as_bytes()).await.unwrap();
    let out = timeout(WAIT, child.wait_with_output()).await.unwrap().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn completion(content: &str) -> Value {
    json!({
        "id": "chatcmpl-s", "object": "chat.completion", "created": 0, "model": "gpt-4o-mini",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": content, "tool_calls": null}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    })
}

async fn mock_llm(reply: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion(reply)))
        .mount(&server)
        .await;
    server
}

fn private_file(path: &Path, body: &str, mode: u32) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A user the supervisor knows, with a login, a worker volume and (optionally) a running worker.
struct User {
    name: String,
    password: String,
    volume: PathBuf,
    secret_file: PathBuf,
    llm: MockServer,
    worker: Option<Child>,
}

struct Deployment {
    dir: TempDir,
    browser: String,
    workers: String,
    registry: PathBuf,
    ca_file: PathBuf,
    policy_file: PathBuf,
    supervisor: Child,
    users: Vec<User>,
}

impl Deployment {
    fn etc(&self) -> PathBuf {
        self.dir.path().join("etc")
    }

    async fn workers_cmd(&self, args: &[&str]) -> (bool, String) {
        let out = drift()
            .arg("workers")
            .arg("--registry")
            .arg(&self.registry)
            .args(args)
            .output()
            .await
            .expect("drift workers");
        (out.status.success(), String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn user(&self, name: &str) -> &User {
        self.users.iter().find(|u| u.name == name).expect("known user")
    }

    /// Registers `name`, writes the secret where only the worker may read it, and (if `run`)
    /// starts the worker.
    async fn add_user(&mut self, name: &str, reply: &str, run: bool) {
        let (ok, secret) = self.workers_cmd(&["add", name]).await;
        assert!(ok, "drift workers add failed");
        let llm = mock_llm(reply).await;
        let volume = self.dir.path().join("volumes").join(name);
        std::fs::create_dir_all(volume.join(".drift")).unwrap();
        std::fs::write(
            volume.join(".drift/config.yaml"),
            format!(
                "default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    \
                 model: gpt-4o-mini\n    api_key: k\n    base_url: {}\n",
                llm.uri()
            ),
        )
        .unwrap();
        let secret_file = self.etc().join(format!("secret-{name}"));
        std::fs::set_permissions(self.etc(), std::fs::Permissions::from_mode(0o755)).unwrap();
        private_file(&secret_file, &secret, 0o400);
        std::fs::set_permissions(self.etc(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let mut user = User {
            name: name.into(),
            password: format!("{name}-pw"),
            volume,
            secret_file,
            llm,
            worker: None,
        };
        if run {
            user.worker = Some(self.spawn_worker(&user));
        }
        self.users.push(user);
    }

    fn spawn_worker(&self, user: &User) -> Child {
        let log = std::fs::File::create(self.dir.path().join(format!("worker-{}.log", user.name)))
            .unwrap();
        drift()
            .args(["worker", "--confinement", "off", "--supervisor", &self.workers])
            .arg("--ca")
            .arg(&self.ca_file)
            .arg("--secret-file")
            .arg(&user.secret_file)
            .arg("--policy")
            .arg(&self.policy_file)
            .arg("--volume")
            .arg(&user.volume)
            .args(["--user", &user.name])
            .env("HOME", &user.volume)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .kill_on_drop(true)
            .spawn()
            .expect("spawn worker")
    }
}

impl Drop for Deployment {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(self.etc(), std::fs::Permissions::from_mode(0o755));
    }
}

/// Starts a supervisor with logins for `names`. Workers are added afterwards with `add_user`.
async fn deploy(names: &[&str]) -> Deployment {
    let dir = tempfile::tempdir().unwrap();
    let etc = dir.path().join("etc");
    std::fs::create_dir_all(&etc).unwrap();
    let registry = dir.path().join("workers.yaml");
    let ca_dir = dir.path().join("ca");
    let policy_file = etc.join("policy.yaml");
    private_file(&policy_file, POLICY, 0o444);

    // The supervisor's own config: logins only, no provider (it runs no agent).
    let home = dir.path().join("supervisor-home");
    std::fs::create_dir_all(home.join(".drift")).unwrap();
    let mut yaml = String::from("web:\n  auth:\n    users:\n");
    for n in names {
        yaml.push_str(&format!("      {n}: \"{}\"\n", hash_with_cli(&format!("{n}-pw")).await));
    }
    std::fs::write(home.join(".drift/config.yaml"), yaml).unwrap();

    let (browser, workers) =
        (format!("127.0.0.1:{}", free_port().await), format!("127.0.0.1:{}", free_port().await));
    let log = std::fs::File::create(dir.path().join("supervisor.log")).unwrap();
    let supervisor = drift()
        .args([
            "--log-level",
            "debug",
            "supervisor",
            "--listen",
            &browser,
            "--worker-listen",
            &workers,
        ])
        .arg("--ca-dir")
        .arg(&ca_dir)
        .arg("--registry")
        .arg(&registry)
        .arg("--policy")
        .arg(&policy_file)
        .arg("--audit-log")
        .arg(dir.path().join("audit.log"))
        .env("HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .spawn()
        .expect("spawn supervisor");

    let d = Deployment {
        ca_file: ca_dir.join("ca.pem"),
        dir,
        browser,
        workers,
        registry,
        policy_file,
        supervisor,
        users: Vec::new(),
    };
    wait_http(&d.browser).await;
    // The CA is created on first start; workers need it before they can be started.
    let deadline = std::time::Instant::now() + WAIT;
    while !d.ca_file.exists() {
        assert!(std::time::Instant::now() < deadline, "the supervisor never wrote its CA");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    d
}

// ---- HTTP + WebSocket helpers (the browser's side) ---------------------------------------------

async fn http(addr: &str, request: &str) -> (u16, Vec<(String, String)>, String) {
    let mut s = timeout(WAIT, TcpStream::connect(addr)).await.unwrap().unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let _ = timeout(WAIT, s.read_to_end(&mut buf)).await;
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    (status, headers, body.to_string())
}

async fn wait_http(addr: &str) {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        if TcpStream::connect(addr).await.is_ok()
            && http(addr, &format!("GET /status HTTP/1.1\r\nHost: {addr}\r\n\r\n")).await.0 == 200
        {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "nothing came up at {addr}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Logs in as `user` and returns the session cookie.
async fn login(addr: &str, user: &str, password: &str) -> Option<String> {
    let body = json!({"username": user, "password": password}).to_string();
    let (status, headers, _) = http(
        addr,
        &format!(
            "POST /auth/login HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nX-Drift-Csrf: 1\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
    .await;
    if status != 200 {
        return None;
    }
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, v)| v.split(';').next().unwrap().to_string())
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn open_ws(addr: &str, cookie: &str) -> Result<Ws, String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = format!("ws://{addr}/acp").into_client_request().unwrap();
    req.headers_mut().insert("cookie", cookie.parse().unwrap());
    timeout(WAIT, tokio_tungstenite::connect_async(req))
        .await
        .map_err(|_| "timed out".to_string())?
        .map(|(ws, _)| ws)
        .map_err(|e| e.to_string())
}

/// What came back for a request.
#[derive(Debug)]
enum Answer {
    Reply(Value),
    /// The socket was closed (or errored) before any reply: the connection was refused or dropped.
    Closed,
    /// Nothing at all within the timeout. Never counts as a refusal: a hung peer proves nothing.
    TimedOut,
}

impl Answer {
    fn reply(self) -> Option<Value> {
        match self {
            Answer::Reply(v) => Some(v),
            _ => None,
        }
    }
}

/// Sends a request and reports what came back.
async fn ask(ws: &mut Ws, id: i64, method: &str, params: Value) -> Answer {
    let line = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string();
    if ws.send(Message::text(line)).await.is_err() {
        return Answer::Closed;
    }
    let waiting = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&t)
                        && v["id"] == json!(id)
                        && v.get("method").is_none()
                    {
                        return Answer::Reply(v);
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Answer::Closed,
                Some(Ok(_)) => {}
            }
        }
    };
    timeout(Duration::from_secs(10), waiting).await.unwrap_or(Answer::TimedOut)
}

async fn call(ws: &mut Ws, id: i64, method: &str, params: Value) -> Option<Value> {
    ask(ws, id, method, params).await.reply()
}

fn init_params() -> Value {
    json!({"protocolVersion": 1, "clientCapabilities": {}})
}

/// initialize + session/new + one prompt; returns the prompt's reply.
async fn one_turn(ws: &mut Ws, cwd: &Path) -> Option<Value> {
    call(ws, 1, "initialize", json!({"protocolVersion": 1, "clientCapabilities": {}})).await?;
    let new =
        call(ws, 2, "session/new", json!({"cwd": cwd.display().to_string(), "mcpServers": []}))
            .await?;
    let session = new["result"]["sessionId"].as_str()?.to_string();
    call(
        ws,
        3,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type":"text","text":"hi"}]}),
    )
    .await
}

async fn wait_for_worker(d: &Deployment, user: &str) {
    // A worker is connected once a browser for that user is served rather than refused; poll that.
    let u = d.user(user);
    let cookie = login(&d.browser, user, &u.password).await.expect("login");
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        if let Ok(mut ws) = open_ws(&d.browser, &cookie).await
            && call(
                &mut ws,
                1,
                "initialize",
                json!({"protocolVersion": 1, "clientCapabilities": {}}),
            )
            .await
            .is_some()
        {
            return;
        }
        if std::time::Instant::now() >= deadline {
            let keep = d.dir.path().to_path_buf();
            let dump = |name: &str| std::fs::read_to_string(keep.join(name)).unwrap_or_default();
            let sup_log = std::fs::read_to_string(keep.join("supervisor-home/.drift/drift.log"))
                .unwrap_or_default();
            let tail = |t: &str| {
                t.lines()
                    .rev()
                    .take(25)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            panic!(
                "worker for {user} never became reachable\n--- supervisor log tail ---\n{}\n--- worker log ---\n{}\n--- audit ---\n{}",
                tail(&sup_log),
                tail(&dump(&format!("worker-{user}.log"))),
                tail(&dump("audit.log"))
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// ----------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_logged_in_user_reaches_their_own_agent_through_the_supervisor() {
    let mut d = deploy(&["alice"]).await;
    d.add_user("alice", "alice's model", true).await;
    wait_for_worker(&d, "alice").await;

    let cookie = login(&d.browser, "alice", "alice-pw").await.expect("login");
    let mut ws = open_ws(&d.browser, &cookie).await.expect("connect");
    let reply = one_turn(&mut ws, &d.user("alice").volume).await.expect("a reply");
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    assert!(
        !d.user("alice").llm.received_requests().await.unwrap().is_empty(),
        "alice's model was never asked"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_users_each_reach_only_their_own_worker() {
    let mut d = deploy(&["alice", "bob"]).await;
    d.add_user("alice", "alice's model", true).await;
    d.add_user("bob", "bob's model", true).await;
    wait_for_worker(&d, "alice").await;
    wait_for_worker(&d, "bob").await;
    let (a0, b0) = (
        d.user("alice").llm.received_requests().await.unwrap().len(),
        d.user("bob").llm.received_requests().await.unwrap().len(),
    );

    for name in ["alice", "bob"] {
        let cookie = login(&d.browser, name, &format!("{name}-pw")).await.unwrap();
        let mut ws = open_ws(&d.browser, &cookie).await.unwrap();
        let reply = one_turn(&mut ws, &d.user(name).volume).await.expect("a reply");
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    }
    assert_eq!(d.user("alice").llm.received_requests().await.unwrap().len(), a0 + 1);
    assert_eq!(d.user("bob").llm.received_requests().await.unwrap().len(), b0 + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_whose_worker_is_not_running_is_refused_not_given_another_users_agent() {
    let mut d = deploy(&["alice", "bob"]).await;
    d.add_user("alice", "alice's model", true).await;
    d.add_user("bob", "bob's model", false).await; // bob has a registered worker that is down
    wait_for_worker(&d, "alice").await;

    let cookie = login(&d.browser, "bob", "bob-pw").await.unwrap();
    let mut ws = open_ws(&d.browser, &cookie).await.expect("the upgrade itself succeeds");
    let reply =
        call(&mut ws, 1, "initialize", json!({"protocolVersion": 1, "clientCapabilities": {}}))
            .await;
    assert!(reply.is_none(), "bob has no worker, so nothing may answer: {reply:?}");
    assert!(d.user("alice").llm.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_login_no_websocket_is_served_at_all() {
    let mut d = deploy(&["alice"]).await;
    d.add_user("alice", "alice's model", true).await;
    wait_for_worker(&d, "alice").await;
    assert!(open_ws(&d.browser, "drift_session=forged").await.is_err());
    assert!(login(&d.browser, "alice", "wrong").await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_is_the_user_its_secret_says_not_the_user_it_claims_to_be() {
    let mut d = deploy(&["alice", "bob"]).await;
    d.add_user("alice", "alice's model", false).await; // alice's real worker is down
    d.add_user("bob", "bob's model", true).await;
    wait_for_worker(&d, "bob").await;

    // A worker that says `--user alice` and works in alice's volume, but holds BOB's secret.
    let log = std::fs::File::create(d.dir.path().join("impostor.log")).unwrap();
    let _impostor = drift()
        .args(["worker", "--confinement", "off", "--supervisor", &d.workers])
        .arg("--ca")
        .arg(&d.ca_file)
        .arg("--secret-file")
        .arg(&d.user("bob").secret_file)
        .arg("--policy")
        .arg(&d.policy_file)
        .arg("--volume")
        .arg(&d.user("alice").volume)
        .args(["--user", "alice"])
        .env("HOME", &d.user("alice").volume)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .spawn()
        .expect("spawn impostor");
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Alice's browser must find nobody: the impostor authenticated as BOB, not as alice.
    let alice = login(&d.browser, "alice", "alice-pw").await.unwrap();
    let mut ws = open_ws(&d.browser, &alice).await.unwrap();
    let init = json!({"protocolVersion": 1, "clientCapabilities": {}});
    assert!(
        call(&mut ws, 1, "initialize", init).await.is_none(),
        "alice was served by a worker that only held bob's secret"
    );
    assert!(d.user("alice").llm.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_user_loses_their_worker_without_a_restart() {
    let mut d = deploy(&["alice"]).await;
    d.add_user("alice", "alice's model", true).await;
    wait_for_worker(&d, "alice").await;
    let (ok, _) = d.workers_cmd(&["remove", "alice"]).await;
    assert!(ok);
    // The supervisor re-reads the registry every couple of seconds; then alice has no worker.
    let cookie = login(&d.browser, "alice", "alice-pw").await.unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let mut ws = open_ws(&d.browser, &cookie).await.unwrap();
        match ask(&mut ws, 1, "initialize", init_params()).await {
            Answer::Closed => return,
            Answer::TimedOut => panic!("a hung connection is not a refusal"),
            Answer::Reply(_) => {}
        }
        assert!(std::time::Instant::now() < deadline, "alice kept her worker after being removed");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rotated_secret_ends_the_old_workers_access() {
    let mut d = deploy(&["alice"]).await;
    d.add_user("alice", "alice's model", true).await;
    wait_for_worker(&d, "alice").await;
    let (ok, _new_secret) = d.workers_cmd(&["rotate", "alice"]).await;
    assert!(ok);
    let cookie = login(&d.browser, "alice", "alice-pw").await.unwrap();
    // The worker still holds the OLD secret, so once the supervisor re-reads the registry it is
    // disconnected and cannot come back.
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let mut ws = open_ws(&d.browser, &cookie).await.unwrap();
        match ask(&mut ws, 1, "initialize", init_params()).await {
            Answer::Closed => return,
            Answer::TimedOut => panic!("a hung connection is not a refusal"),
            Answer::Reply(_) => {}
        }
        assert!(std::time::Instant::now() < deadline, "the old secret kept working after rotation");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_supervisor_itself_never_calls_a_model_even_when_it_is_given_one() {
    // Give the SUPERVISOR's own config a provider pointing at a canary model. If it ran an agent
    // (or built a provider) at all, a conversation would reach the canary; instead the user's
    // own model, behind their worker, must be the only thing that is asked.
    let canary = mock_llm("the supervisor's own model").await;
    let mut d = deploy(&["alice"]).await;
    let sup_cfg = d.dir.path().join("supervisor-home/.drift/config.yaml");
    let mut cfg = std::fs::read_to_string(&sup_cfg).unwrap();
    cfg.push_str(&format!(
        "default_provider: canary\nproviders:\n  canary:\n    type: openai-compatible\n    \
         model: gpt-4o-mini\n    api_key: k\n    base_url: {}\n",
        canary.uri()
    ));
    std::fs::write(&sup_cfg, cfg).unwrap();
    // The running supervisor read its config at start-up, so restart it with the canary in place.
    d.supervisor.kill().await.unwrap();
    let ca = d.dir.path().join("ca");
    let home = d.dir.path().join("supervisor-home");
    d.supervisor = drift()
        .args(["supervisor", "--listen", &d.browser, "--worker-listen", &d.workers])
        .arg("--ca-dir")
        .arg(&ca)
        .arg("--registry")
        .arg(&d.registry)
        .arg("--policy")
        .arg(&d.policy_file)
        .env("HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_http(&d.browser).await;
    d.add_user("alice", "alice's model", true).await;
    wait_for_worker(&d, "alice").await;

    let cookie = login(&d.browser, "alice", "alice-pw").await.unwrap();
    let mut ws = open_ws(&d.browser, &cookie).await.unwrap();
    let reply = one_turn(&mut ws, &d.user("alice").volume).await.expect("a reply");
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");

    assert!(
        !d.user("alice").llm.received_requests().await.unwrap().is_empty(),
        "the worker's model must be asked"
    );
    assert!(
        canary.received_requests().await.unwrap().is_empty(),
        "the supervisor must never call a model itself"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_supervisor_refuses_to_face_the_network_without_tls_or_a_proxy_and_binds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("h");
    std::fs::create_dir_all(home.join(".drift")).unwrap();
    // A login is configured, so the only thing missing is transport security.
    let hash = hash_with_cli("pw").await;
    std::fs::write(
        home.join(".drift/config.yaml"),
        format!("web:\n  auth:\n    users:\n      alice: \"{hash}\"\n"),
    )
    .unwrap();
    let policy = dir.path().join("policy.yaml");
    std::fs::write(&policy, POLICY).unwrap();
    let (browser, workers) =
        (format!("0.0.0.0:{}", free_port().await), format!("127.0.0.1:{}", free_port().await));
    let out = timeout(
        WAIT,
        drift()
            .args(["supervisor", "--listen", &browser, "--worker-listen", &workers])
            .arg("--ca-dir")
            .arg(dir.path().join("ca"))
            .arg("--registry")
            .arg(dir.path().join("w.yaml"))
            .arg("--policy")
            .arg(&policy)
            .env("HOME", &home)
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .expect("must exit, not serve")
    .unwrap();
    assert!(!out.status.success(), "an exposed listener with no TLS must be refused");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.to_lowercase().contains("tls") || err.contains("proxy"), "{err}");
    // Nothing was bound: neither the browser port nor the worker port, and no CA was created.
    assert!(TcpStream::connect(browser.replace("0.0.0.0", "127.0.0.1")).await.is_err());
    assert!(TcpStream::connect(&workers).await.is_err());
    assert!(!dir.path().join("ca").exists(), "a refused start must not have created a CA");
}

// ---- the supervisor's own policy enforcement ---------------------------------------------------
//
// The worker enforces the policy too (see worker_e2e.rs). To show the SUPERVISOR is a line of
// defence in its own right, these tests give the worker a policy that forbids nothing, so the only
// thing that can stop an attack is the supervisor's filter.

impl Deployment {
    /// Rewrites the worker-side policy file the next worker will read.
    fn set_worker_policy(&self, yaml: &str) -> PathBuf {
        let path = self.etc().join("permissive-policy.yaml");
        std::fs::set_permissions(self.etc(), std::fs::Permissions::from_mode(0o755)).unwrap();
        private_file(&path, yaml, 0o444);
        std::fs::set_permissions(self.etc(), std::fs::Permissions::from_mode(0o555)).unwrap();
        path
    }

    /// Like `add_user` with a running worker, but the worker is given `policy` instead of the
    /// supervisor's.
    async fn add_user_with_worker_policy(&mut self, name: &str, reply: &str, policy: &Path) {
        self.add_user(name, reply, false).await;
        let user = self.users.iter().position(|u| u.name == name).expect("just added");
        let log =
            std::fs::File::create(self.dir.path().join(format!("worker-{name}.log"))).unwrap();
        let child = drift()
            .args(["worker", "--confinement", "off", "--supervisor", &self.workers])
            .arg("--ca")
            .arg(&self.ca_file)
            .arg("--secret-file")
            .arg(&self.users[user].secret_file)
            .arg("--policy")
            .arg(policy)
            .arg("--volume")
            .arg(&self.users[user].volume)
            .args(["--user", name])
            .env("HOME", &self.users[user].volume)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .kill_on_drop(true)
            .spawn()
            .expect("spawn worker");
        self.users[user].worker = Some(child);
    }
}

impl Deployment {
    /// Starts the already-registered user's worker under `policy`.
    async fn add_user_with_worker_policy_started(&mut self, name: &str, policy: &Path) {
        let user = self.users.iter().position(|u| u.name == name).expect("registered");
        let log =
            std::fs::File::create(self.dir.path().join(format!("worker-{name}.log"))).unwrap();
        let child = drift()
            .args(["worker", "--confinement", "off", "--supervisor", &self.workers])
            .arg("--ca")
            .arg(&self.ca_file)
            .arg("--secret-file")
            .arg(&self.users[user].secret_file)
            .arg("--policy")
            .arg(policy)
            .arg("--volume")
            .arg(&self.users[user].volume)
            .args(["--user", name])
            .env("HOME", &self.users[user].volume)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .kill_on_drop(true)
            .spawn()
            .expect("spawn worker");
        self.users[user].worker = Some(child);
    }
}

/// A conversation up to a ready session; returns the socket and session id.
async fn ready_session(d: &Deployment, name: &str) -> (Ws, String) {
    let cookie = login(&d.browser, name, &format!("{name}-pw")).await.expect("login");
    let mut ws = open_ws(&d.browser, &cookie).await.expect("connect");
    call(&mut ws, 1, "initialize", init_params()).await.expect("initialize");
    let cwd = d.user(name).volume.display().to_string();
    let new = call(&mut ws, 2, "session/new", json!({"cwd": cwd, "mcpServers": []}))
        .await
        .expect("session/new");
    let sid = new["result"]["sessionId"].as_str().expect("session id").to_string();
    (ws, sid)
}

/// What mode the worker says the session is in.
async fn mode_of(ws: &mut Ws, sid: &str, cwd: &Path, id: i64) -> String {
    let load = call(
        ws,
        id,
        "session/load",
        json!({"sessionId": sid, "cwd": cwd.display().to_string(), "mcpServers": []}),
    )
    .await
    .expect("session/load");
    load["result"]["modes"]["currentModeId"].as_str().unwrap_or("?").to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_supervisor_refuses_a_forbidden_mode_switch_even_when_the_worker_would_allow_it() {
    let mut d = deploy(&["alice"]).await;
    let permissive = d.set_worker_policy("disabled_tools: []\n");
    d.add_user_with_worker_policy("alice", "m", &permissive).await;
    wait_for_worker(&d, "alice").await;
    let (mut ws, sid) = ready_session(&d, "alice").await;
    let cwd = d.user("alice").volume.clone();

    // Control: this very worker, asked directly, WOULD switch to bypass. Prove it through the
    // permitted route first, otherwise "refused" below could just mean "the worker refuses".
    let probe = call(&mut ws, 10, "session/set_mode", json!({"sessionId": sid, "modeId": "plan"}))
        .await
        .unwrap();
    assert!(probe.get("error").is_none(), "a permitted mode must work: {probe}");

    let refused =
        call(&mut ws, 11, "session/set_mode", json!({"sessionId": sid, "modeId": "bypass"}))
            .await
            .unwrap();
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    assert!(refused["error"]["message"].as_str().unwrap().contains("bypass"), "{refused}");
    assert_eq!(mode_of(&mut ws, &sid, &cwd, 12).await, "plan", "the mode must not have changed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_supervisor_refuses_slash_mode_and_shell_escape_in_a_prompt_before_the_worker_sees_them()
 {
    let mut d = deploy(&["alice"]).await;
    let permissive = d.set_worker_policy("disabled_tools: []\n");
    d.add_user_with_worker_policy("alice", "m", &permissive).await;
    wait_for_worker(&d, "alice").await;
    let (mut ws, sid) = ready_session(&d, "alice").await;
    let cwd = d.user("alice").volume.clone();
    let marker = cwd.join("ESCAPED");

    for (id, text) in [
        (20, "/mode bypass"),
        (21, "/mode auto_approve"),
        (22, "!touch ESCAPED"),
        (23, "  /mode bypass"),
    ] {
        let params = json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]});
        let reply = call(&mut ws, id, "session/prompt", params).await.unwrap();
        // Whether a text is an attack is exactly what the worker's own parsers say; a leading
        // space after `!` or `/` makes it ordinary text, which is allowed through.
        let attack = text.trim_start().starts_with("/mode") || text.starts_with('!');
        assert_eq!(reply.get("error").is_some(), attack, "{text:?}: {reply}");
    }
    assert!(!marker.exists(), "the shell escape ran: the supervisor let `!` through");
    assert_eq!(mode_of(&mut ws, &sid, &cwd, 24).await, "enforce", "`/mode bypass` took effect");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_supervisors_filter_the_same_attacks_succeed_which_is_what_makes_the_test_mean_something()
 {
    // The control: a supervisor whose policy forbids nothing, in front of the same permissive
    // worker. Every attack that was refused above now works.
    let dir_policy = "disabled_tools: []\n";
    let mut d = deploy(&["alice"]).await;
    // Restart the supervisor with a permissive policy of its own.
    let permissive = d.set_worker_policy(dir_policy);
    d.supervisor.kill().await.unwrap();
    let home = d.dir.path().join("supervisor-home");
    d.supervisor = drift()
        .args(["supervisor", "--listen", &d.browser, "--worker-listen", &d.workers])
        .arg("--ca-dir")
        .arg(d.dir.path().join("ca"))
        .arg("--registry")
        .arg(&d.registry)
        .arg("--policy")
        .arg(&permissive)
        .env("HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_http(&d.browser).await;
    d.add_user_with_worker_policy("alice", "m", &permissive).await;
    wait_for_worker(&d, "alice").await;
    let (mut ws, sid) = ready_session(&d, "alice").await;
    let cwd = d.user("alice").volume.clone();

    let ok = call(&mut ws, 30, "session/set_mode", json!({"sessionId": sid, "modeId": "bypass"}))
        .await
        .unwrap();
    assert!(ok.get("error").is_none(), "with no filter anywhere, bypass is reachable: {ok}");
    assert_eq!(mode_of(&mut ws, &sid, &cwd, 31).await, "bypass");
    let params = json!({"sessionId": sid, "prompt": [{"type": "text", "text": "!touch ESCAPED"}]});
    call(&mut ws, 32, "session/prompt", params).await.unwrap();
    assert!(cwd.join("ESCAPED").exists(), "and the shell escape runs");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_way_of_writing_the_attack_is_refused_over_the_wire() {
    let mut d = deploy(&["alice"]).await;
    let permissive = d.set_worker_policy("disabled_tools: []\n");
    d.add_user_with_worker_policy("alice", "m", &permissive).await;
    wait_for_worker(&d, "alice").await;
    // Held open for the whole test: the session must exist while the attacks are tried on others.
    let (_session_socket, sid) = ready_session(&d, "alice").await;
    let cwd = d.user("alice").volume.clone();
    let s = &sid;
    // Each of these switched the mode on the real worker (measured), so each must now end the
    // connection or be answered with an error - never reach the worker.
    let attacks: Vec<String> = vec![
        json!([{"jsonrpc":"2.0","id":40,"method":"session/set_mode","params":{"sessionId":s,"modeId":"bypass"}}]).to_string(),
        format!(r#"{{"jsonrpc":"2.0","id":41,"method":"session/set_mode","params":{{"sessionId":"{s}","modeId":"plan","modeId":"bypass"}}}}"#),
        format!(r#"{{"jsonrpc":"2.0","id":42,"method":"session/cancel","method":"session/set_mode","params":{{"sessionId":"{s}","modeId":"bypass"}}}}"#),
        format!(r#"{{"jsonrpc":"2.0","id":43,"method":"session\/set_mode","params":{{"sessionId":"{s}","modeId":"b\u0079pass"}}}}"#),
        json!({"jsonrpc":"2.0","id":44,"method":"session/set_mode","params":[s,"bypass"]}).to_string(),
        json!({"jsonrpc":"2.0","id":45,"method":"session/prompt","params":[s,[{"type":"text","text":"/mode bypass"}]]}).to_string(),
    ];
    for (i, attack) in attacks.iter().enumerate() {
        // Each attack may end the connection, so use a fresh one each time and check the mode on
        // yet another.
        let cookie = login(&d.browser, "alice", "alice-pw").await.unwrap();
        let mut attacker = open_ws(&d.browser, &cookie).await.unwrap();
        attacker.send(Message::text(attack.clone())).await.unwrap();
        // Give a (wrongly) forwarded frame time to take effect.
        tokio::time::sleep(Duration::from_millis(400)).await;
        drop(attacker);
        let cookie = login(&d.browser, "alice", "alice-pw").await.unwrap();
        let mut checker = open_ws(&d.browser, &cookie).await.unwrap();
        call(&mut checker, 100, "initialize", init_params()).await.expect("initialize");
        assert_eq!(
            mode_of(&mut checker, s, &cwd, 101).await,
            "enforce",
            "attack #{i} changed the mode: {attack}"
        );
    }
    drop(_session_socket);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_does_not_honour_the_policy_is_cut_off_and_asked_to_stop() {
    // The worker is given a policy that forbids nothing, so it will happily report `bypass`; the
    // supervisor's policy forbids it. A worker that reports a mode the policy forbids has shown
    // its own enforcement failed, which is exactly what the backstop exists to catch.
    let mut d = deploy(&["alice"]).await;
    let permissive = d.set_worker_policy("disabled_tools: []\n");
    // Start the worker in bypass by its own configuration, which only a permissive policy allows.
    d.add_user("alice", "m", false).await;
    let cfg = d.user("alice").volume.join(".drift/config.yaml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str("permissions:\n  mode: bypass\n");
    std::fs::write(&cfg, text).unwrap();
    let user = d.users.iter().position(|u| u.name == "alice").unwrap();
    let log = std::fs::File::create(d.dir.path().join("worker-alice.log")).unwrap();
    let worker = drift()
        .args(["worker", "--confinement", "off", "--supervisor", &d.workers])
        .arg("--ca")
        .arg(&d.ca_file)
        .arg("--secret-file")
        .arg(&d.users[user].secret_file)
        .arg("--policy")
        .arg(&permissive)
        .arg("--volume")
        .arg(&d.users[user].volume)
        .args(["--user", "alice"])
        .env("HOME", &d.users[user].volume)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .spawn()
        .expect("spawn worker");
    d.users[user].worker = Some(worker);
    // `initialize` carries no mode, so it is answered as soon as the worker is connected and does
    // not trip the violation (wait_for_worker would, by also creating a session).
    let cookie = login(&d.browser, "alice", "alice-pw").await.unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    let mut ws = loop {
        let mut ws = open_ws(&d.browser, &cookie).await.unwrap();
        if call(&mut ws, 1, "initialize", init_params()).await.is_some() {
            break ws;
        }
        assert!(std::time::Instant::now() < deadline, "the worker never connected");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let cwd = d.user("alice").volume.display().to_string();
    // The worker's reply to session/new reports its effective mode: bypass. The supervisor must
    // cut the connection rather than hand that reply to the browser.
    let new = ask(&mut ws, 2, "session/new", json!({"cwd": cwd, "mcpServers": []})).await;
    assert!(
        matches!(new, Answer::Closed),
        "the browser must not be shown a session the policy forbids: {new:?}"
    );

    // And the worker was told to stop: it exits (a stop request is a clean shutdown).
    let exited = timeout(WAIT, d.users[user].worker.as_mut().unwrap().wait()).await;
    assert!(exited.is_ok(), "the worker that broke the policy was left running");
}

// ---- the audit trail ---------------------------------------------------------------------------

impl Deployment {
    /// Every record in the supervisor's audit log so far.
    fn audit(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.path().join("audit.log"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).expect("every audit line is JSON"))
            .collect()
    }

    fn audit_text(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("audit.log")).unwrap_or_default()
    }

    async fn wait_audit(&self, what: &str, want: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            let records = self.audit();
            if want(&records) {
                return records;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "audit never showed {what}; saw {records:#?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

fn has(records: &[Value], event: &str, user: &str) -> bool {
    records.iter().any(|r| r["event"] == event && r["user"] == user)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_audit_log_tells_the_story_of_a_session_and_never_what_was_said() {
    let mut d = deploy(&["alice"]).await;
    d.add_user("alice", "THE-MODELS-REPLY-CANARY", true).await;
    wait_for_worker(&d, "alice").await;
    let cookie = login(&d.browser, "alice", "alice-pw").await.unwrap();
    let mut ws = open_ws(&d.browser, &cookie).await.unwrap();
    call(&mut ws, 1, "initialize", init_params()).await.unwrap();
    let cwd = d.user("alice").volume.display().to_string();
    let new = call(&mut ws, 2, "session/new", json!({"cwd": cwd, "mcpServers": []})).await.unwrap();
    let sid = new["result"]["sessionId"].as_str().unwrap().to_string();
    // A prompt carrying text that must never reach the log, and a refused attack carrying more.
    let secret_prompt = "my password is PROMPT-CANARY-7731";
    let params = json!({"sessionId": sid, "prompt": [{"type": "text", "text": secret_prompt}]});
    call(&mut ws, 3, "session/prompt", params).await.unwrap();
    let attack =
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "!echo ATTACK-CANARY-9902"}]});
    let refused = call(&mut ws, 4, "session/prompt", attack).await.unwrap();
    assert!(refused.get("error").is_some(), "{refused}");
    let bad_mode =
        call(&mut ws, 5, "session/set_mode", json!({"sessionId": sid, "modeId": "bypass"}))
            .await
            .unwrap();
    assert!(bad_mode.get("error").is_some());
    // A proper WebSocket close, as a browser tab closing normally sends.
    ws.close(None).await.unwrap();
    while ws.next().await.is_some() {}

    let records = d
        .wait_audit("the whole story", |r| {
            has(r, "worker_connected", "alice")
                && has(r, "connection_opened", "alice")
                && has(r, "connection_ended", "alice")
                && r.iter().filter(|x| x["event"] == "request_refused").count() >= 2
        })
        .await;
    assert!(
        has(&records, "registry_changed", "")
            || records.iter().any(|r| r["event"] == "registry_changed"),
        "{records:#?}"
    );

    // The refusals name the request and the reason, and nothing the user typed.
    let refusals: Vec<&Value> =
        records.iter().filter(|r| r["event"] == "request_refused").collect();
    assert!(refusals.iter().all(|r| r["user"] == "alice"));
    let methods: Vec<&str> = refusals.iter().map(|r| r["method"].as_str().unwrap()).collect();
    assert!(
        methods.contains(&"session/prompt") && methods.contains(&"session/set_mode"),
        "{methods:?}"
    );
    // Records appear in the order things happened.
    let order: Vec<&str> = records.iter().filter_map(|r| r["event"].as_str()).collect();
    let pos = |name: &str| order.iter().position(|e| *e == name).unwrap();
    assert!(
        pos("worker_connected") < pos("connection_opened")
            && pos("connection_opened") < pos("connection_ended"),
        "{order:?}"
    );
    let ended = records.iter().find(|r| r["event"] == "connection_ended").unwrap();
    assert_eq!(ended["outcome"], "closed");
    assert!(ended["duration_ms"].as_u64().is_some());

    let text = d.audit_text();
    for canary in
        ["PROMPT-CANARY-7731", "ATTACK-CANARY-9902", "THE-MODELS-REPLY-CANARY", "alice-pw"]
    {
        assert!(!text.contains(canary), "{canary} reached the audit log:\n{text}");
    }
    // Neither the worker secret, nor its digest, nor the login cookie.
    let secret = std::fs::read_to_string(&d.user("alice").secret_file).unwrap();
    let cookie_value = cookie.split('=').nth(1).unwrap_or("").to_string();
    assert!(!text.contains(secret.trim()), "the worker secret is in the audit log");
    assert!(
        !text
            .contains(&drift_link::secret::WorkerSecret::parse(&secret).unwrap().digest().to_hex()),
        "its digest is in the audit log"
    );
    assert!(
        cookie_value.len() < 8 || !text.contains(&cookie_value),
        "the session cookie is in the audit log"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_with_a_wrong_secret_and_a_user_with_no_worker_are_both_in_the_audit_log() {
    let mut d = deploy(&["alice", "bob"]).await;
    d.add_user("alice", "m", true).await;
    d.add_user("bob", "m", false).await; // registered, never started
    wait_for_worker(&d, "alice").await;

    // A worker presenting a secret nobody was given.
    let bogus = drift_link::secret::WorkerSecret::generate();
    let f = d.etc().join("secret-bogus");
    std::fs::set_permissions(d.etc(), std::fs::Permissions::from_mode(0o755)).unwrap();
    private_file(&f, bogus.as_str(), 0o400);
    std::fs::set_permissions(d.etc(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let _impostor = drift()
        .args(["worker", "--confinement", "off", "--supervisor", &d.workers])
        .arg("--ca")
        .arg(&d.ca_file)
        .arg("--secret-file")
        .arg(&f)
        .arg("--policy")
        .arg(&d.policy_file)
        .arg("--volume")
        .arg(&d.user("alice").volume)
        .args(["--user", "alice"])
        .env("HOME", &d.user("alice").volume)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    // Bob logs in; his worker is down.
    let cookie = login(&d.browser, "bob", "bob-pw").await.unwrap();
    let mut ws = open_ws(&d.browser, &cookie).await.unwrap();
    assert!(call(&mut ws, 1, "initialize", init_params()).await.is_none());

    let records = d
        .wait_audit("the refusals", |r| {
            r.iter().any(|x| x["event"] == "worker_refused")
                && r.iter().any(|x| x["event"] == "connection_refused" && x["user"] == "bob")
        })
        .await;
    let refused = records.iter().find(|r| r["event"] == "worker_refused").unwrap();
    assert_eq!(refused["status"], 401);
    assert_eq!(refused["ip"], "127.0.0.1");
    let bob =
        records.iter().find(|r| r["event"] == "connection_refused" && r["user"] == "bob").unwrap();
    assert_eq!(bob["why"], "no worker running");
    assert!(!d.audit_text().contains(bogus.as_str()), "the wrong secret reached the audit log");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adding_rotating_and_removing_users_is_audited_by_name() {
    let mut d = deploy(&["alice"]).await;
    d.add_user("alice", "m", false).await;
    d.wait_audit("alice added", |r| {
        r.iter().any(|x| {
            x["event"] == "registry_changed"
                && x["added"].as_array().is_some_and(|a| a.contains(&json!("alice")))
        })
    })
    .await;
    let (ok, new_secret) = d.workers_cmd(&["rotate", "alice"]).await;
    assert!(ok);
    d.wait_audit("alice rotated", |r| {
        r.iter().any(|x| {
            x["event"] == "registry_changed"
                && x["rotated"].as_array().is_some_and(|a| a.contains(&json!("alice")))
        })
    })
    .await;
    let (ok, _) = d.workers_cmd(&["remove", "alice"]).await;
    assert!(ok);
    let records = d
        .wait_audit("alice removed", |r| {
            r.iter().any(|x| {
                x["event"] == "registry_changed"
                    && x["removed"].as_array().is_some_and(|a| a.contains(&json!("alice")))
            })
        })
        .await;
    assert_eq!(
        records.iter().filter(|r| r["event"] == "registry_changed").count(),
        3,
        "one record per real change: {records:#?}"
    );
    assert!(!d.audit_text().contains(&new_secret), "a rotated secret reached the audit log");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_breaks_the_policy_is_in_the_audit_log_as_a_violation_that_stopped_it() {
    let mut d = deploy(&["alice"]).await;
    let permissive = d.set_worker_policy("disabled_tools: []\n");
    d.add_user("alice", "m", false).await;
    let cfg = d.user("alice").volume.join(".drift/config.yaml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str("permissions:\n  mode: bypass\n");
    std::fs::write(&cfg, text).unwrap();
    d.add_user_with_worker_policy_started("alice", &permissive).await;
    let cookie = login(&d.browser, "alice", "alice-pw").await.unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    let mut ws = loop {
        let mut ws = open_ws(&d.browser, &cookie).await.unwrap();
        if call(&mut ws, 1, "initialize", init_params()).await.is_some() {
            break ws;
        }
        assert!(std::time::Instant::now() < deadline, "the worker never connected");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let cwd = d.user("alice").volume.display().to_string();
    let _ = ask(&mut ws, 2, "session/new", json!({"cwd": cwd, "mcpServers": []})).await;
    let records =
        d.wait_audit("the violation", |r| r.iter().any(|x| x["event"] == "violation")).await;
    let v = records.iter().find(|r| r["event"] == "violation").unwrap();
    assert_eq!((v["user"].as_str(), v["stop_worker"].as_bool()), (Some("alice"), Some(true)));
    assert!(v["reason"].as_str().unwrap().contains("bypass"), "{v}");
    assert!(
        records.iter().any(|r| r["event"] == "connection_ended" && r["outcome"] == "violation"),
        "{records:#?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_supervisor_whose_audit_log_cannot_be_written_refuses_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("h");
    std::fs::create_dir_all(home.join(".drift")).unwrap();
    let policy = dir.path().join("policy.yaml");
    std::fs::write(&policy, POLICY).unwrap();
    let blocker = dir.path().join("a-file");
    std::fs::write(&blocker, "x").unwrap();
    let (browser, workers) =
        (format!("127.0.0.1:{}", free_port().await), format!("127.0.0.1:{}", free_port().await));
    let out = timeout(
        WAIT,
        drift()
            .args(["supervisor", "--listen", &browser, "--worker-listen", &workers])
            .arg("--ca-dir")
            .arg(dir.path().join("ca"))
            .arg("--registry")
            .arg(dir.path().join("w.yaml"))
            .arg("--policy")
            .arg(&policy)
            .arg("--audit-log")
            .arg(blocker.join("audit.log"))
            .env("HOME", &home)
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .expect("must exit")
    .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("audit log"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        TcpStream::connect(&browser).await.is_err(),
        "nothing may be serving without its audit trail"
    );
    assert!(!dir.path().join("ca").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_that_vanishes_without_closing_is_audited_as_dropped_not_as_an_error() {
    let mut d = deploy(&["alice"]).await;
    d.add_user("alice", "m", true).await;
    wait_for_worker(&d, "alice").await;
    let before = d.audit().iter().filter(|r| r["event"] == "connection_ended").count();
    let cookie = login(&d.browser, "alice", "alice-pw").await.unwrap();
    let mut ws = open_ws(&d.browser, &cookie).await.unwrap();
    call(&mut ws, 1, "initialize", init_params()).await.unwrap();
    drop(ws); // no close frame: a closed laptop, a dropped network
    let records = d
        .wait_audit("the drop", |r| {
            r.iter().filter(|x| x["event"] == "connection_ended").count() > before
        })
        .await;
    let ended: Vec<&Value> = records.iter().filter(|r| r["event"] == "connection_ended").collect();
    assert_eq!(ended.last().unwrap()["outcome"], "browser_dropped", "{ended:?}");
}
