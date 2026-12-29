//! Binary-level end-to-end tests for cookie login on the WebSocket transport.
//!
//! These start the real `drift` binary with a `web.auth.users` table, perform
//! real HTTP `POST /auth/login` requests, and use the cookie that comes back
//! to open (or fail to open) a real WebSocket -- so they prove the user table,
//! session store, CSRF gate, throttling, audit log and WebSocket admission are
//! actually wired together, not just correct in isolation.

use std::process::Stdio;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const IO_TIMEOUT: Duration = Duration::from_secs(20);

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

/// Produces an argon2 hash by running the real `drift auth hash-password`
/// (password piped on stdin), so the CLI the docs tell operators to use is
/// itself exercised.
async fn hash_with_cli(password: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["auth", "hash-password"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn hash-password");
    child.stdin.take().unwrap().write_all(format!("{password}\n").as_bytes()).await.unwrap();
    let out = timeout(IO_TIMEOUT, child.wait_with_output()).await.unwrap().unwrap();
    assert!(out.status.success(), "hash-password failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn write_config(home: &std::path::Path, users: &[(&str, &str)], extra: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let mut yaml = String::from(
        "default_provider: mock\n\
         providers:\n\
        \x20 mock:\n\
        \x20   type: openai-compatible\n\
        \x20   model: gpt-4o-mini\n\
        \x20   api_key: test-key\n\
        \x20   base_url: http://127.0.0.1:1\n",
    );
    if !users.is_empty() {
        yaml.push_str("web:\n  auth:\n    users:\n");
        for (name, hash) in users {
            yaml.push_str(&format!("      {name}: \"{hash}\"\n"));
        }
    }
    yaml.push_str(extra);
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

/// Like `write_config`, but `auth_extra` lines (e.g. `session_idle_seconds: 1`)
/// go *inside* `web.auth`, indented to match.
fn write_config_with_auth(home: &std::path::Path, users: &[(&str, &str)], auth_extra: &[&str]) {
    write_config(home, users, "");
    let path = home.join(".drift/config.yaml");
    let mut yaml = std::fs::read_to_string(&path).unwrap();
    for line in auth_extra {
        yaml.push_str(&format!("    {line}\n"));
    }
    std::fs::write(path, yaml).unwrap();
}

async fn start_custom(auth_extra: &[&str], env: &[(&str, &str)]) -> Fixture {
    let hash = hash_with_cli("alice-pw").await;
    let home = TempDir::new().unwrap();
    write_config_with_auth(home.path(), &[("alice", &hash)], auth_extra);
    let addr = format!("127.0.0.1:{}", free_port().await);
    let server = spawn_with_env(home.path(), &addr, env);
    wait_ready(&addr).await;
    Fixture { home_path: home.path().to_path_buf(), _home: home, addr, _server: server }
}

fn spawn(home: &std::path::Path, addr: &str) -> Child {
    spawn_with_env(home, addr, &[])
}

fn spawn_with_env(home: &std::path::Path, addr: &str, env: &[(&str, &str)]) -> Child {
    let log = std::fs::File::create(home.join("drift-stderr.log")).unwrap();
    Command::new(env!("CARGO_BIN_EXE_drift"))
        .envs(env.iter().copied())
        .args([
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
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift")
}

/// A parsed HTTP response.
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

async fn http(addr: &str, request: &str) -> Resp {
    let mut s = timeout(IO_TIMEOUT, TcpStream::connect(addr)).await.unwrap().unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let _ = timeout(IO_TIMEOUT, s.read_to_end(&mut buf)).await;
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
    Resp { status, headers, body: body.to_string() }
}

/// `POST` a JSON body to `path` as a same-origin browser page would.
async fn post(addr: &str, path: &str, body: &str, extra: &str) -> Resp {
    http(
        addr,
        &format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\n\
             X-Drift-Csrf: 1\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n{extra}\r\n{body}",
            body.len()
        ),
    )
    .await
}

fn login_body(user: &str, pw: &str) -> String {
    serde_json::json!({"username": user, "password": pw}).to_string()
}

/// Opens a WebSocket upgrade request, optionally with a cookie, returning the
/// HTTP status line code (101 = upgraded).
async fn ws_status(addr: &str, cookie: Option<&str>, query: &str) -> u16 {
    let cookie = cookie.map(|c| format!("Cookie: {c}\r\n")).unwrap_or_default();
    http(
        addr,
        &format!(
            "GET /acp{query} HTTP/1.1\r\nHost: {addr}\r\n{cookie}Upgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        ),
    )
    .await
    .status
}

async fn wait_ready(addr: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        if TcpStream::connect(addr).await.is_ok()
            && http(addr, &format!("GET /status HTTP/1.1\r\nHost: {addr}\r\n\r\n")).await.status
                == 200
        {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "server never came up at {addr}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn session_cookie_pair(resp: &Resp) -> String {
    let set = resp.header("set-cookie").expect("Set-Cookie on login");
    set.split(';').next().unwrap().to_string()
}

struct Fixture {
    _home: TempDir,
    home_path: std::path::PathBuf,
    addr: String,
    _server: Child,
}

async fn start(users: &[(&str, &str)], extra_cfg: &str) -> Fixture {
    start_with_env(users, extra_cfg, &[]).await
}

async fn start_with_env(users: &[(&str, &str)], extra_cfg: &str, env: &[(&str, &str)]) -> Fixture {
    let home = TempDir::new().unwrap();
    write_config(home.path(), users, extra_cfg);
    let addr = format!("127.0.0.1:{}", free_port().await);
    let server = spawn_with_env(home.path(), &addr, env);
    wait_ready(&addr).await;
    Fixture { home_path: home.path().to_path_buf(), _home: home, addr, _server: server }
}

async fn start_with_alice(extra_cfg: &str) -> Fixture {
    let hash = hash_with_cli("alice-pw").await;
    start(&[("alice", &hash)], extra_cfg).await
}

// ---------------------------------------------------------------------------

#[tokio::test]
async fn hash_password_cli_emits_a_phc_argon2id_string() {
    let h = hash_with_cli("anything").await;
    assert!(h.starts_with("$argon2id$"), "got {h}");
}

#[tokio::test]
async fn login_then_websocket_with_the_cookie_succeeds() {
    let f = start_with_alice("").await;

    let login = post(&f.addr, "/auth/login", &login_body("alice", "alice-pw"), "").await;
    assert_eq!(login.status, 200, "body: {}", login.body);
    assert_eq!(login.json()["username"], "alice");
    let cookie = session_cookie_pair(&login);

    assert_eq!(ws_status(&f.addr, Some(&cookie), "").await, 101);
}

#[tokio::test]
async fn websocket_without_a_session_is_refused_once_users_are_configured() {
    let f = start_with_alice("").await;
    assert_eq!(ws_status(&f.addr, None, "").await, 401);
    assert_eq!(ws_status(&f.addr, Some("drift_session=forged"), "").await, 401);
}

#[tokio::test]
async fn listen_secret_admits_when_users_are_configured_and_a_wrong_token_does_not() {
    // Cookie login and `--listen-secret` are both doors. A wrong token is 401,
    // not a second chance at the cookie gate.
    let hash = hash_with_cli("alice-pw").await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &[("alice", &hash)], "");
    let addr = format!("127.0.0.1:{}", free_port().await);
    let log = std::fs::File::create(home.path().join("e.log")).unwrap();
    let _server = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args([
            "acp",
            "--no-session-persistence",
            "--loop",
            "__e2e_none__",
            "--listen",
            &addr,
            "--listen-secret",
            "s3cret",
        ])
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_ready(&addr).await;
    assert_eq!(ws_status(&addr, None, "?token=s3cret").await, 101);
    assert_eq!(ws_status(&addr, None, "?token=nope").await, 401);
    assert_eq!(ws_status(&addr, None, "").await, 401);
}

#[tokio::test]
async fn without_a_user_table_the_old_token_behaviour_is_unchanged() {
    let home = TempDir::new().unwrap();
    write_config(home.path(), &[], "");
    let addr = format!("127.0.0.1:{}", free_port().await);
    let log = std::fs::File::create(home.path().join("e.log")).unwrap();
    let _server = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args([
            "acp",
            "--no-session-persistence",
            "--loop",
            "__e2e_none__",
            "--listen",
            &addr,
            "--listen-secret",
            "s3cret",
        ])
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_ready(&addr).await;
    assert_eq!(ws_status(&addr, None, "?token=s3cret").await, 101);
    assert_eq!(ws_status(&addr, None, "?token=nope").await, 401);
}

#[tokio::test]
async fn wrong_password_and_unknown_user_return_the_same_401() {
    let f = start_with_alice("").await;
    let wrong = post(&f.addr, "/auth/login", &login_body("alice", "nope"), "").await;
    let ghost = post(&f.addr, "/auth/login", &login_body("ghost", "nope"), "").await;
    assert_eq!(wrong.status, 401);
    assert_eq!(ghost.status, 401);
    assert_eq!(wrong.body, ghost.body, "bodies must not reveal which part was wrong");
    assert!(wrong.header("set-cookie").is_none());
}

#[tokio::test]
async fn session_cookie_has_the_hardening_attributes() {
    let f = start_with_alice("").await;
    let login = post(&f.addr, "/auth/login", &login_body("alice", "alice-pw"), "").await;
    let set = login.header("set-cookie").unwrap();
    for attr in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age="] {
        assert!(set.contains(attr), "missing {attr}: {set}");
    }
    // Plain loopback HTTP: a `Secure` cookie would be dropped by the browser.
    assert!(!set.contains("Secure"), "Secure must not be set over plain http: {set}");
    assert_eq!(login.header("cache-control"), Some("no-store"));
}

#[tokio::test]
async fn logout_ends_the_session_and_the_cookie_stops_working() {
    let f = start_with_alice("").await;
    let login = post(&f.addr, "/auth/login", &login_body("alice", "alice-pw"), "").await;
    let cookie = session_cookie_pair(&login);
    assert_eq!(ws_status(&f.addr, Some(&cookie), "").await, 101);

    let out = post(&f.addr, "/auth/logout", "", &format!("Cookie: {cookie}\r\n")).await;
    assert_eq!(out.status, 200);
    assert!(out.header("set-cookie").unwrap().contains("Max-Age=0"));
    assert_eq!(ws_status(&f.addr, Some(&cookie), "").await, 401, "revoked server-side");
}

#[tokio::test]
async fn login_is_refused_without_the_csrf_header_or_from_a_foreign_origin() {
    let f = start_with_alice("").await;
    let body = login_body("alice", "alice-pw");

    let no_header = http(
        &f.addr,
        &format!(
            "POST /auth/login HTTP/1.1\r\nHost: {a}\r\nOrigin: http://{a}\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len(),
            a = f.addr
        ),
    )
    .await;
    assert_eq!(no_header.status, 403);
    assert!(no_header.header("set-cookie").is_none());

    let foreign = http(
        &f.addr,
        &format!(
            "POST /auth/login HTTP/1.1\r\nHost: {a}\r\nOrigin: https://evil.example.org\r\n\
             X-Drift-Csrf: 1\r\nContent-Length: {}\r\n\r\n{body}",
            body.len(),
            a = f.addr
        ),
    )
    .await;
    assert_eq!(foreign.status, 403);
    assert!(foreign.header("set-cookie").is_none());

    let no_origin = http(
        &f.addr,
        &format!(
            "POST /auth/login HTTP/1.1\r\nHost: {a}\r\nX-Drift-Csrf: 1\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len(),
            a = f.addr
        ),
    )
    .await;
    assert_eq!(no_origin.status, 403, "a state-changing POST must carry an Origin");
}

#[tokio::test]
async fn get_on_the_login_endpoint_is_refused() {
    let f = start_with_alice("").await;
    let r = http(
        &f.addr,
        &format!(
            "GET /auth/login HTTP/1.1\r\nHost: {a}\r\nOrigin: http://{a}\r\nX-Drift-Csrf: 1\r\n\r\n",
            a = f.addr
        ),
    )
    .await;
    assert_eq!(r.status, 403);
}

#[tokio::test]
async fn malformed_login_bodies_are_400_and_do_not_count_as_failures() {
    let f = start_with_alice("web_unused: 1\n").await;
    for body in ["not json", "{}", r#"{"username":"alice"}"#, r#"{"username":"","password":"x"}"#] {
        let r = post(&f.addr, "/auth/login", body, "").await;
        assert_eq!(r.status, 400, "body {body:?} -> {}", r.body);
    }
    // After a pile of bad requests the account is still usable.
    let ok = post(&f.addr, "/auth/login", &login_body("alice", "alice-pw"), "").await;
    assert_eq!(ok.status, 200);
}

#[tokio::test]
async fn oversized_login_body_is_refused() {
    let f = start_with_alice("").await;
    let big = login_body("alice", &"x".repeat(8 * 1024));
    let r = post(&f.addr, "/auth/login", &big, "").await;
    assert_eq!(r.status, 400, "got: {}", r.body);
}

#[tokio::test]
async fn repeated_failures_throttle_even_the_correct_password() {
    let f = start_with_alice("").await;
    for _ in 0..5 {
        let r = post(&f.addr, "/auth/login", &login_body("alice", "wrong"), "").await;
        assert_eq!(r.status, 401);
    }
    let locked = post(&f.addr, "/auth/login", &login_body("alice", "alice-pw"), "").await;
    assert_eq!(locked.status, 429, "body: {}", locked.body);
    assert!(locked.header("retry-after").is_some(), "must tell the client when to retry");
    assert!(locked.json()["retry_after_seconds"].as_u64().unwrap() >= 1);
    assert!(locked.header("set-cookie").is_none());
}

#[tokio::test]
async fn login_is_a_404_when_no_users_are_configured() {
    let f = start(&[], "").await;
    let r = post(&f.addr, "/auth/login", &login_body("alice", "x"), "").await;
    assert_eq!(r.status, 404);
}

#[tokio::test]
async fn audit_log_records_events_but_never_secrets() {
    let f = start_with_alice("").await;
    let _ = post(&f.addr, "/auth/login", &login_body("alice", "WRONG-PASSWORD-123"), "").await;
    let ok = post(&f.addr, "/auth/login", &login_body("alice", "alice-pw"), "").await;
    let cookie = session_cookie_pair(&ok);
    let token = cookie.split_once('=').unwrap().1.to_string();
    let _ = ws_status(&f.addr, Some(&cookie), "").await;
    let _ = post(&f.addr, "/auth/logout", "", &format!("Cookie: {cookie}\r\n")).await;

    let audit = std::fs::read_to_string(f.home_path.join(".drift/audit.log")).unwrap();
    for event in ["login_failure", "login_success", "ws_accepted", "logout"] {
        assert!(audit.contains(event), "missing {event} in audit log:\n{audit}");
    }
    for secret in ["WRONG-PASSWORD-123", "alice-pw", token.as_str()] {
        assert!(!audit.contains(secret), "audit log leaked a secret: {secret}");
    }
    // The general drift log must not carry credentials either.
    let log = std::fs::read_to_string(f.home_path.join(".drift/drift.log")).unwrap_or_default();
    for secret in ["WRONG-PASSWORD-123", "alice-pw", token.as_str()] {
        assert!(!log.contains(secret), "drift.log leaked a secret: {secret}");
    }
}

#[tokio::test]
async fn plaintext_password_in_the_config_is_rejected_at_startup() {
    let home = TempDir::new().unwrap();
    write_config(home.path(), &[("alice", "just-a-password")], "");
    let addr = format!("127.0.0.1:{}", free_port().await);
    let log_path = home.path().join("e.log");
    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["acp", "--no-session-persistence", "--loop", "__e2e_none__", "--listen", &addr])
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&log_path).unwrap()))
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status = timeout(Duration::from_secs(30), child.wait()).await.unwrap().unwrap();
    assert!(!status.success(), "must refuse a plaintext password");
    let stderr = std::fs::read_to_string(&log_path).unwrap();
    assert!(stderr.contains("alice") && stderr.contains("hash-password"), "got: {stderr}");
}

// ---------------------------------------------------------------------------
// An open WebSocket follows its login session
// ---------------------------------------------------------------------------

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn open_ws(addr: &str, cookie: &str) -> Ws {
    let mut req = format!("ws://{addr}/acp").into_client_request().unwrap();
    req.headers_mut().insert("Cookie", cookie.parse().unwrap());
    let (ws, resp) = timeout(IO_TIMEOUT, tokio_tungstenite::connect_async(req))
        .await
        .expect("handshake timed out")
        .expect("handshake failed");
    assert_eq!(resp.status().as_u16(), 101);
    ws
}

async fn login_cookie(addr: &str) -> String {
    let r = post(addr, "/auth/login", &login_body("alice", "alice-pw"), "").await;
    assert_eq!(r.status, 200, "body: {}", r.body);
    session_cookie_pair(&r)
}

/// Reads until the server closes the socket (or the stream ends) and reports
/// how long that took, or `None` if it was still open at `limit`. Reading is
/// what lets the client answer the server's pings, so a connection that
/// survives here is alive because of the *session*, not because it was ignored.
async fn closed_within(ws: &mut Ws, limit: Duration) -> Option<Duration> {
    let started = std::time::Instant::now();
    let ended = timeout(limit, async {
        loop {
            match ws.next().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    ended.ok().map(|()| started.elapsed())
}

fn drift_log(f: &Fixture) -> String {
    std::fs::read_to_string(f.home_path.join(".drift/drift.log")).unwrap_or_default()
}

#[tokio::test]
async fn logout_closes_a_websocket_that_is_already_open() {
    let f = start_with_alice("").await;
    let cookie = login_cookie(&f.addr).await;
    let mut ws = open_ws(&f.addr, &cookie).await;

    let out = post(&f.addr, "/auth/logout", "", &format!("Cookie: {cookie}\r\n")).await;
    assert_eq!(out.status, 200);

    let took = closed_within(&mut ws, Duration::from_secs(5)).await;
    assert!(took.is_some(), "an open socket must not survive its user logging out");
}

#[tokio::test]
async fn a_silent_websocket_is_closed_when_its_session_goes_idle_even_though_pings_flow() {
    // Allow CI scheduling headroom between login and the WebSocket handshake.
    // Server pings every 100ms and the client answers each one, so the socket
    // is never quiet at the transport level. Only the *user* is silent.
    let f = start_custom(&["session_idle_seconds: 3"], &[("DRIFT_WS_FAST_KEEPALIVE", "1")]).await;
    let cookie = login_cookie(&f.addr).await;
    let mut ws = open_ws(&f.addr, &cookie).await;

    let took = closed_within(&mut ws, Duration::from_secs(8))
        .await
        .expect("pongs must not keep an idle login session alive");
    assert!(took >= Duration::from_millis(500), "closed implausibly early: {took:?}");
}

#[tokio::test]
async fn user_traffic_keeps_a_websocket_open_past_the_idle_period() {
    let f = start_custom(&["session_idle_seconds: 3"], &[("DRIFT_WS_FAST_KEEPALIVE", "1")]).await;
    let cookie = login_cookie(&f.addr).await;
    let mut ws = open_ws(&f.addr, &cookie).await;

    // 5s of requests every 300ms on a 3s idle limit.
    let started = std::time::Instant::now();
    let mut id = 100;
    while started.elapsed() < Duration::from_secs(5) {
        id += 1;
        ws.send(Message::text(
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":"no/such/method"}).to_string(),
        ))
        .await
        .expect("socket closed while the user was active");
        // Drain whatever came back (error replies, pings) without blocking.
        while let Ok(Some(Ok(_))) = timeout(Duration::from_millis(30), ws.next()).await {}
        tokio::time::sleep(Duration::from_millis(270)).await;
    }
    // Still usable...
    ws.send(Message::text(
        serde_json::json!({"jsonrpc":"2.0","id":999,"method":"no/such/method"}).to_string(),
    ))
    .await
    .expect("an active user's socket must still be open");
    // ...and it closes once the user stops.
    assert!(
        closed_within(&mut ws, Duration::from_secs(8)).await.is_some(),
        "it must still end when the user goes quiet"
    );
}

// ---------------------------------------------------------------------------
// The connection knows who it belongs to
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_admitted_connection_is_attributed_to_its_login_user() {
    let f = start_with_alice("").await;
    let cookie = login_cookie(&f.addr).await;
    let _ws = open_ws(&f.addr, &cookie).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let log = drift_log(&f);
    assert!(log.contains("belongs to user \"alice\""), "owner not recorded; log:\n{log}");
}

#[tokio::test]
async fn a_connection_without_login_has_no_owner() {
    let home = TempDir::new().unwrap();
    write_config(home.path(), &[], "");
    let addr = format!("127.0.0.1:{}", free_port().await);
    let _server = spawn(home.path(), &addr);
    wait_ready(&addr).await;
    let (_ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/acp")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let log = std::fs::read_to_string(home.path().join(".drift/drift.log")).unwrap_or_default();
    assert!(log.contains("no authenticated owner"), "log:\n{log}");
    assert!(!log.contains("belongs to user"), "must not invent an owner; log:\n{log}");
}

// ---------------------------------------------------------------------------
// A spray that never repeats a username or address
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_global_failure_cap_trips_before_any_per_key_throttle() {
    // Per-user and per-address limits are 5, so three failures on three
    // different usernames trip neither -- only the global cap can refuse next.
    let f =
        start_custom(&["global_failure_limit: 3", "global_failure_window_seconds: 600"], &[]).await;
    for u in ["ghost1", "ghost2", "ghost3"] {
        let r = post(&f.addr, "/auth/login", &login_body(u, "x"), "").await;
        assert_eq!(r.status, 401);
    }
    let r = post(&f.addr, "/auth/login", &login_body("alice", "alice-pw"), "").await;
    assert_eq!(r.status, 429, "body: {}", r.body);
    assert!(r.header("set-cookie").is_none());
}

#[tokio::test]
async fn a_misspelled_web_auth_key_stops_startup_instead_of_being_ignored() {
    let home = TempDir::new().unwrap();
    let hash = hash_with_cli("pw").await;
    write_config_with_auth(home.path(), &[("alice", &hash)], &["session_idle_secs: 5"]);
    let addr = format!("127.0.0.1:{}", free_port().await);
    let log_path = home.path().join("e.log");
    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["acp", "--no-session-persistence", "--loop", "__e2e_none__", "--listen", &addr])
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&log_path).unwrap()))
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status = timeout(Duration::from_secs(30), child.wait()).await.unwrap().unwrap();
    assert!(!status.success(), "a typo in a security setting must not fall back to a default");
    let stderr = std::fs::read_to_string(&log_path).unwrap();
    assert!(stderr.contains("session_idle_secs"), "got: {stderr}");
}

/// A login table makes this a web deployment, so the strict listen rules apply
/// even with no other new flag: passwords must not cross the network in clear.
#[tokio::test]
async fn a_remote_bind_with_logins_and_no_tls_is_refused_at_startup() {
    let hash = hash_with_cli("alice-pw").await;
    let home = TempDir::new().unwrap();
    write_config(home.path(), &[("alice", &hash)], "");
    let port = free_port().await;
    let mut child = spawn(home.path(), &format!("0.0.0.0:{port}"));
    let status = timeout(IO_TIMEOUT, child.wait()).await.expect("drift did not exit").unwrap();
    assert!(!status.success(), "must refuse to start");
    let log = std::fs::read_to_string(home.path().join("drift-stderr.log")).unwrap_or_default();
    assert!(log.contains("without TLS"), "got: {log}");
}

// OAuth-only configuration must activate the same gate as password login.
async fn oauth_fixture(base: &str) -> Fixture {
    let home = TempDir::new().unwrap();
    let addr = format!("127.0.0.1:{}", free_port().await);
    let mut cfg = format!("web:\n  auth:\n    oauth:\n      public_url: http://{addr}\n");
    for (name, subject) in [("google", "sub-1"), ("github", "42"), ("gitlab", "42")] {
        cfg.push_str(&format!("      {name}:\n        client_id: {name}-test\n        client_secret: {name}-secret\n        users:\n          '{subject}': alice\n"));
        if name == "gitlab" {
            cfg.push_str(&format!("        base_url: {base}\n"));
        }
    }
    write_config(home.path(), &[], &cfg);
    let server = spawn(home.path(), &addr);
    wait_ready(&addr).await;
    Fixture { home_path: home.path().to_path_buf(), _home: home, addr, _server: server }
}

fn oauth_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(IO_TIMEOUT)
        .build()
        .unwrap()
}

fn oauth_cookie(r: &reqwest::Response, name: &str) -> String {
    r.headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap())
        .find(|v| v.starts_with(&format!("{name}=")))
        .expect("missing cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

async fn oauth_start(
    c: &reqwest::Client,
    f: &Fixture,
    name: &str,
    next: Option<&str>,
) -> (reqwest::Url, String) {
    let mut req = c.get(format!("http://{}/auth/oauth/{name}/start", f.addr));
    if let Some(next) = next {
        req = req.query(&[("next", next)]);
    }
    let r = req.send().await.unwrap();
    assert_eq!(r.status(), 302);
    let cookie = oauth_cookie(&r, "drift_oauth_state");
    let h = r.headers()["set-cookie"].to_str().unwrap();
    assert!(h.contains("HttpOnly") && h.contains("SameSite=Lax") && h.contains("Path=/auth/oauth"));
    let url = reqwest::Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
    let q: std::collections::HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(q["state"], cookie.split_once('=').unwrap().1);
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["code_challenge"].len(), 43);
    assert_eq!(q["client_id"], format!("{name}-test"));
    assert_eq!(q["redirect_uri"], format!("http://{}/auth/oauth/{name}/callback", f.addr));
    assert!(!url.as_str().contains("secret"));
    (url, cookie)
}

async fn oauth_callback(
    c: &reqwest::Client,
    f: &Fixture,
    name: &str,
    state: &str,
    cookie: Option<&str>,
    code: &str,
) -> reqwest::Response {
    let mut req = c
        .get(format!("http://{}/auth/oauth/{name}/callback", f.addr))
        .query(&[("state", state), ("code", code)])
        .header("origin", "https://provider.example");
    if let Some(cookie) = cookie {
        req = req.header("cookie", cookie);
    }
    req.send().await.unwrap()
}

async fn oauth_ws(f: &Fixture, cookie: &str) {
    let mut req = format!("ws://{}/acp", f.addr).into_client_request().unwrap();
    req.headers_mut().insert("cookie", cookie.parse().unwrap());
    let (mut ws, r) =
        timeout(IO_TIMEOUT, tokio_tungstenite::connect_async(req)).await.unwrap().unwrap();
    assert_eq!(r.status(), 101);
    ws.close(None).await.unwrap();
}

fn oauth_form(r: &wiremock::Request) -> std::collections::HashMap<String, String> {
    let mut url = reqwest::Url::parse("http://localhost/").unwrap();
    url.set_query(Some(std::str::from_utf8(&r.body).unwrap()));
    url.query_pairs().into_owned().collect()
}

fn oauth_pkce(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut result = String::new();
    let (mut bits, mut n) = (0u32, 0);
    for byte in Sha256::digest(verifier.as_bytes()) {
        bits = (bits << 8) | u32::from(byte);
        n += 8;
        while n >= 6 {
            n -= 6;
            result.push(alphabet[((bits >> n) & 63) as usize] as char);
        }
    }
    if n > 0 {
        result.push(alphabet[((bits << (6 - n)) & 63) as usize] as char);
    }
    result
}

#[tokio::test]
async fn oauth_provider_redirects_and_state_rejections() {
    let mock = wiremock::MockServer::start().await;
    let f = oauth_fixture(&mock.uri()).await;
    let c = oauth_client();
    assert_eq!(ws_status(&f.addr, None, "").await, 401);
    let methods = c.get(format!("http://{}/auth/methods", f.addr)).send().await.unwrap();
    assert_eq!(methods.status(), 200);
    assert_eq!(
        methods.json::<serde_json::Value>().await.unwrap(),
        serde_json::json!({"password":false,"oauth":["google","github","gitlab"]})
    );
    let gitlab = format!("{}/oauth/authorize", mock.uri());
    for (name, endpoint, scope) in [
        ("google", "https://accounts.google.com/o/oauth2/v2/auth", "openid email"),
        ("github", "https://github.com/login/oauth/authorize", "read:user"),
        ("gitlab", gitlab.as_str(), "read_user"),
    ] {
        let (url, cookie) = oauth_start(&c, &f, name, None).await;
        assert_eq!(url.as_str().split('?').next().unwrap(), endpoint);
        let q: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(q["scope"], scope);
        if name == "google" {
            assert_eq!(q["access_type"], "offline");
            assert_eq!(q["prompt"], "consent");
        }
        for (state, supplied) in
            [(q["state"].as_ref(), None), ("wrong-state", Some(cookie.as_str()))]
        {
            let r = oauth_callback(&c, &f, name, state, supplied, "fake").await;
            assert_eq!(r.status(), 400);
            assert!(!r.headers().contains_key("set-cookie"));
        }
        let r = c
            .get(format!("http://{}/auth/oauth/{name}/start", f.addr))
            .query(&[("next", "https://evil.example/callback")])
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
    }
    let (_, cookie) = oauth_start(&c, &f, "gitlab", None).await;
    let state = cookie.split_once('=').unwrap().1;
    assert_eq!(oauth_callback(&c, &f, "github", state, Some(&cookie), "fake").await.status(), 400);
    assert_eq!(oauth_callback(&c, &f, "gitlab", state, Some(&cookie), "fake").await.status(), 400);
    assert!(mock.received_requests().await.unwrap().is_empty());
    assert_eq!(
        c.get(format!("http://{}/auth/oauth/unknown/start", f.addr)).send().await.unwrap().status(),
        404
    );
}

#[tokio::test]
async fn oauth_gitlab_exchange_refresh_logout_and_replay() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let mock = MockServer::start().await;
    let f = oauth_fixture(&mock.uri()).await;
    let c = oauth_client();
    let next = "http://127.0.0.1:43111/cb/test";
    let (url, state_cookie) = oauth_start(&c, &f, "gitlab", Some(next)).await;
    let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    let challenge = q["code_challenge"].clone();
    let redirect = q["redirect_uri"].clone();
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(header("accept", "application/json"))
        .and(move |r: &wiremock::Request| {
            let f = oauth_form(r);
            f.get("grant_type").is_some_and(|v| v == "authorization_code")
                && f.get("code").is_some_and(|v| v == "test-code")
                && f.get("client_id").is_some_and(|v| v == "gitlab-test")
                && f.get("client_secret").is_some_and(|v| v == "gitlab-secret")
                && f.get("redirect_uri") == Some(&redirect)
                && f.get("code_verifier").is_some_and(|v| oauth_pkce(v) == challenge)
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "access-only", "refresh_token": "refresh-original"
        })))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v4/user"))
        .and(header("authorization", "Bearer access-only"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 42})))
        .expect(1)
        .mount(&mock)
        .await;
    let r = oauth_callback(&c, &f, "gitlab", &q["state"], Some(&state_cookie), "test-code").await;
    assert_eq!(r.status(), 302);
    let session = oauth_cookie(&r, "drift_session");
    let url = reqwest::Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
    assert_eq!(url.as_str().split('?').next().unwrap(), next);
    let returned: std::collections::HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(returned["drift_session"], session.split_once('=').unwrap().1);
    assert_eq!(returned["refresh_token"], "refresh-original");
    assert!(!url.as_str().contains("access-only"));
    assert!(
        r.headers()
            .get_all("set-cookie")
            .iter()
            .any(|h| h.to_str().unwrap().starts_with("drift_oauth_state=;"))
    );
    assert!(!r.text().await.unwrap().contains("access-only"));
    oauth_ws(&f, &session).await;
    assert_eq!(
        oauth_callback(&c, &f, "gitlab", &q["state"], Some(&state_cookie), "test-code")
            .await
            .status(),
        400
    );
    assert_eq!(
        post(&f.addr, "/auth/logout", "", &format!("Cookie: {session}\r\n")).await.status,
        200
    );
    assert_eq!(ws_status(&f.addr, Some(&session), "").await, 401);

    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(|r: &wiremock::Request| {
            let f = oauth_form(r);
            f.get("grant_type").is_some_and(|v| v == "refresh_token")
                && f.get("refresh_token").is_some_and(|v| v == "refresh-original")
                && f.get("client_id").is_some_and(|v| v == "gitlab-test")
                && f.get("client_secret").is_some_and(|v| v == "gitlab-secret")
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "access-renewed", "refresh_token": "refresh-rotated"
        })))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v4/user"))
        .and(header("authorization", "Bearer access-renewed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 42})))
        .expect(1)
        .mount(&mock)
        .await;
    let endpoint = format!("http://{}/auth/oauth/gitlab/refresh", f.addr);
    let body = serde_json::json!({"refresh_token": "refresh-original"});
    assert_eq!(c.post(&endpoint).json(&body).send().await.unwrap().status(), 403);
    let r = c
        .post(&endpoint)
        .header("origin", format!("http://{}", f.addr))
        .header("x-drift-csrf", "1")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let new_session = oauth_cookie(&r, "drift_session");
    assert_ne!(new_session, session);
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["refresh_token"], "refresh-rotated");
    oauth_ws(&f, &new_session).await;
    mock.verify().await;
}

#[tokio::test]
async fn scheduler_rpc_lists_timers_for_a_session_and_rejects_unknown_sessions() {
    use serde_json::json;
    let f = start_with_alice("").await;
    let cookie = login_cookie(&f.addr).await;
    let mut ws = open_ws(&f.addr, &cookie).await;
    let initialized = poll_rpc(
        &mut ws,
        50,
        "initialize",
        json!({
            "protocolVersion": 1, "clientCapabilities": {}
        }),
    )
    .await;
    assert!(initialized.get("result").is_some(), "{initialized}");
    let missing_path = f.home_path.join("no-such-project");
    let missing = poll_rpc(
        &mut ws,
        54,
        "session/new",
        json!({
            "cwd": missing_path.to_string_lossy(), "mcpServers": []
        }),
    )
    .await;
    assert_eq!(missing["error"]["code"], -32602, "{missing}");
    assert!(missing["error"]["message"].as_str().unwrap().contains("project folder"));
    let file_path = f.home_path.join(".drift/config.yaml");
    let not_dir = poll_rpc(
        &mut ws,
        55,
        "session/new",
        json!({
            "cwd": file_path.to_string_lossy(), "mcpServers": []
        }),
    )
    .await;
    assert_eq!(not_dir["error"]["code"], -32602, "{not_dir}");
    let before = poll_rpc(&mut ws, 56, "session/list", json!({})).await;
    assert_eq!(before["result"]["sessions"].as_array().map(Vec::len), Some(0), "{before}");
    let created = poll_rpc(
        &mut ws,
        51,
        "session/new",
        json!({
            "cwd": f.home_path.to_string_lossy(), "mcpServers": []
        }),
    )
    .await;
    let sid = created["result"]["sessionId"].as_str().expect("session/new must succeed");
    let timers =
        poll_rpc(&mut ws, 52, "_cc.leafai/session/scheduler", json!({"sessionId": sid})).await;
    assert_eq!(timers["result"]["timers"], json!([]));
    let unknown =
        poll_rpc(&mut ws, 53, "_cc.leafai/session/scheduler", json!({"sessionId": "absent"})).await;
    assert_eq!(unknown["error"]["code"], -32602);
}

#[tokio::test]
async fn scheduler_rpc_does_not_show_another_users_timers() {
    use serde_json::json;
    let a = hash_with_cli("alice-pw").await;
    let b = hash_with_cli("bob-pw").await;
    let f = start(&[("alice", &a), ("bob", &b)], "").await;
    // Project-local discovery is visible to its owner, but secret-bearing MCP
    // fields must never be included in the inventory response.
    let mcp_dir = f.home_path.join(".drift");
    std::fs::create_dir_all(&mcp_dir).unwrap();
    std::fs::write(mcp_dir.join("mcp.yaml"),
        "servers:\n  - name: visible-mcp\n    enabled: false\n    command: /bin/false\n    auth_header: INVENTORY_SECRET_DO_NOT_LEAK\n").unwrap();
    let skill_dir = f.home_path.join(".agents/skills/visible-skill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), "# Skill body that must not be returned").unwrap();
    let mut alice = open_ws(&f.addr, &login_cookie(&f.addr).await).await;
    let bob_login = post(&f.addr, "/auth/login", &login_body("bob", "bob-pw"), "").await;
    assert_eq!(bob_login.status, 200);
    let mut bob = open_ws(&f.addr, &session_cookie_pair(&bob_login)).await;
    let init = json!({"protocolVersion": 1, "clientCapabilities": {}});
    assert!(poll_rpc(&mut alice, 60, "initialize", init.clone()).await.get("result").is_some());
    assert!(poll_rpc(&mut bob, 61, "initialize", init).await.get("result").is_some());
    let created = poll_rpc(
        &mut alice,
        62,
        "session/new",
        json!({
            "cwd": f.home_path.to_string_lossy(), "mcpServers": []
        }),
    )
    .await;
    let sid = created["result"]["sessionId"].as_str().unwrap();
    assert_eq!(
        poll_rpc(&mut alice, 63, "_cc.leafai/session/scheduler", json!({"sessionId": sid})).await["result"]
            ["timers"],
        json!([])
    );
    let denied =
        poll_rpc(&mut bob, 64, "_cc.leafai/session/scheduler", json!({"sessionId": sid})).await;
    assert_eq!(denied["error"]["code"], -32602, "{denied}");
    // Inventory uses the same session-ownership boundary and never exposes
    // shared host-level peer/configuration data to authenticated accounts.
    // The folder browser is scoped to an owned project. A signed-in user
    // cannot browse the host root or another account's working directory.
    let project_dir = f.home_path.join("safe-project");
    std::fs::create_dir(&project_dir).unwrap();
    std::fs::write(f.home_path.join("visible-file.txt"), "not a directory").unwrap();
    let browsed = poll_rpc(
        &mut alice,
        80,
        "_cc.leafai/workspace/project_dirs",
        json!({
            "sessionId": sid, "path": ""
        }),
    )
    .await;
    assert_eq!(
        browsed["result"]["root"],
        f.home_path.canonicalize().unwrap().to_string_lossy().as_ref(),
        "{browsed}"
    );
    assert!(
        browsed["result"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "safe-project")
    );
    assert!(
        !browsed["result"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "visible-file.txt")
    );
    let denied_root =
        poll_rpc(&mut alice, 81, "_cc.leafai/workspace/project_dirs", json!({"path":""})).await;
    assert_eq!(denied_root["error"]["code"], -32602, "{denied_root}");
    let denied_bob = poll_rpc(
        &mut bob,
        82,
        "_cc.leafai/workspace/project_dirs",
        json!({"sessionId": sid, "path":""}),
    )
    .await;
    assert_eq!(denied_bob["error"]["code"], -32602, "{denied_bob}");
    let denied_escape = poll_rpc(
        &mut alice,
        83,
        "_cc.leafai/workspace/project_dirs",
        json!({"sessionId":sid, "path":"../"}),
    )
    .await;
    assert_eq!(denied_escape["error"]["code"], -32602, "{denied_escape}");
    let denied_hidden = poll_rpc(
        &mut alice,
        84,
        "_cc.leafai/workspace/project_dirs",
        json!({"sessionId":sid, "path":".drift"}),
    )
    .await;
    assert_eq!(denied_hidden["error"]["code"], -32602, "{denied_hidden}");
    let denied_creation = poll_rpc(
        &mut bob,
        85,
        "_cc.leafai/workspace/project_mkdir",
        json!({"sessionId":sid,"path":"","name":"bad"}),
    )
    .await;
    assert_eq!(denied_creation["error"]["code"], -32602, "{denied_creation}");
    let denied_host_create = poll_rpc(
        &mut alice,
        86,
        "_cc.leafai/workspace/project_mkdir",
        json!({"path":"","name":"bad"}),
    )
    .await;
    assert_eq!(denied_host_create["error"]["code"], -32602, "{denied_host_create}");
    let invalid_creation = poll_rpc(
        &mut alice,
        87,
        "_cc.leafai/workspace/project_mkdir",
        json!({"sessionId":sid,"path":"","name":"../escape"}),
    )
    .await;
    assert_eq!(invalid_creation["error"]["code"], -32602, "{invalid_creation}");
    let created_folder = poll_rpc(
        &mut alice,
        88,
        "_cc.leafai/workspace/project_mkdir",
        json!({"sessionId":sid,"path":"safe-project","name":"nested"}),
    )
    .await;
    assert_eq!(created_folder["result"]["path"], "safe-project/nested", "{created_folder}");
    assert!(project_dir.join("nested").is_dir());
    let allowed =
        poll_rpc(&mut alice, 65, "_cc.leafai/workspace/inventory", json!({"sessionId": sid})).await;
    assert_eq!(allowed["result"]["scope"], "project", "{allowed}");
    assert!(allowed["result"]["skills"].is_array());
    assert_eq!(allowed["result"]["mcpServers"][0]["name"], "visible-mcp");
    assert_eq!(allowed["result"]["skills"][0]["name"], "visible-skill");
    assert_eq!(allowed["result"]["peers"], json!([]));
    let body = allowed.to_string();
    assert!(!body.contains("INVENTORY_SECRET_DO_NOT_LEAK"), "{body}");
    assert!(!body.contains("Skill body that must not be returned"));
    let denied =
        poll_rpc(&mut bob, 66, "_cc.leafai/workspace/inventory", json!({"sessionId": sid})).await;
    assert_eq!(denied["error"]["code"], -32602, "{denied}");
    let missing = poll_rpc(&mut alice, 67, "_cc.leafai/workspace/inventory", json!({})).await;
    assert_eq!(missing["error"]["code"], -32602, "{missing}");
}

async fn poll_rpc(
    ws: &mut Ws,
    id: u64,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    use serde_json::{Value, json};
    ws.send(Message::text(
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string(),
    ))
    .await
    .unwrap();
    timeout(IO_TIMEOUT, async {
        loop {
            if let Message::Text(text) = ws.next().await.unwrap().unwrap() {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["id"] == id {
                    return frame;
                }
            }
        }
    })
    .await
    .expect("waiting for ACP response")
}

#[cfg(feature = "zulip")]
#[tokio::test]
async fn a_zulip_session_is_discovered_and_loaded_only_by_its_mapped_web_user() {
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };
    let zulip = MockServer::start().await;
    Mock::given(path("/api/v1/register"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"queue_id":"q","last_event_id":0})),
        )
        .mount(&zulip)
        .await;
    Mock::given(path("/api/v1/messages"))
        .and(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":1})))
        .mount(&zulip)
        .await;
    let event = |id, sender| {
        json!({"type":"message","id":id,"message":{
            "id":id,"sender_id":sender,"sender_email":"user@example.test","type":"stream",
            "subject":"control","display_recipient":"drift","content":"new ~"
        }})
    };
    Mock::given(path("/api/v1/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"events":[
            event(1,99),event(2,10),event(3,20)
        ]})))
        .up_to_n_times(1)
        .mount(&zulip)
        .await;
    Mock::given(path("/api/v1/events"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_json(json!({"events":[]})),
        )
        .mount(&zulip)
        .await;
    let config = format!(
        "zulip:\n  server_url: {}\n  bot_email: bot@example.test\n  api_key: test\n  allowed_user_ids: [10,20,99]\n  user_map:\n    10: alice\n    20: bob\n",
        zulip.uri()
    );
    let hash = hash_with_cli("alice-pw").await;
    let f = start(&[("alice", &hash), ("bob", &hash)], &config).await;
    let mut ids: Vec<String> = Vec::new();
    for owner in ["alice", "bob"] {
        let login = post(&f.addr, "/auth/login", &login_body(owner, "alice-pw"), "").await;
        let mut ws = open_ws(&f.addr, &session_cookie_pair(&login)).await;
        poll_rpc(&mut ws, 1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{}}))
            .await;
        let poll = json!({"_meta":{"cc.leafai/sessionPoll":true}});
        let mut entry = None;
        for i in 2..52 {
            let list = poll_rpc(&mut ws, i, "session/list", poll.clone()).await;
            let rows = list["result"]["sessions"].as_array().unwrap();
            if !rows.is_empty() {
                assert_eq!(rows.len(), 1, "{list}");
                entry = Some(rows[0].clone());
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let row = entry.unwrap_or_else(|| panic!("no session for {owner}: {}", drift_log(&f)));
        assert_eq!(row["_meta"]["active"], true);
        assert!(row["_meta"].get("messageCount").is_none());
        let id = row["sessionId"].as_str().unwrap();
        let load = |id: &str| json!({"sessionId":id,"cwd":row["cwd"],"mcpServers":[],"_meta":{"cc.leafai/activeOnly":true}});
        assert!(poll_rpc(&mut ws, 60, "session/load", load(id)).await.get("result").is_some());
        if let Some(other) = ids.first() {
            assert_ne!(id, other);
            assert!(
                poll_rpc(&mut ws, 61, "session/load", load(other)).await.get("error").is_some()
            );
        }
        ids.push(id.to_owned());
        let full = poll_rpc(&mut ws, 62, "session/list", json!({})).await;
        assert_eq!(full["result"]["sessions"][0]["_meta"]["connectionCount"], 2);
        if owner == "bob" {
            // A stale automatic load must not revive a session after a close.
            let close = poll_rpc(&mut ws, 63, "session/close", json!({"sessionId":id})).await;
            assert!(close.get("result").is_some(), "{close}");
            assert!(poll_rpc(&mut ws, 64, "session/load", load(id)).await.get("error").is_some());
        }
    }
}

#[tokio::test]
async fn automatic_session_polls_do_not_extend_a_login() {
    use serde_json::json;
    let f = start_custom(&["session_idle_seconds: 3"], &[("DRIFT_WS_FAST_KEEPALIVE", "1")]).await;
    let mut ws = open_ws(&f.addr, &login_cookie(&f.addr).await).await;
    poll_rpc(&mut ws, 1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{}})).await;
    for id in 2..50 {
        let req = json!({"jsonrpc":"2.0","id":id,"method":"session/list","params":{"_meta":{"cc.leafai/sessionPoll":true}}});
        if ws.send(Message::text(req.to_string())).await.is_err() {
            return;
        }
        if closed_within(&mut ws, Duration::from_millis(250)).await.is_some() {
            return;
        }
    }
    panic!("background session polls kept an idle login alive");
}

#[tokio::test]
async fn project_registry_isolates_owners_and_rejects_duplicates() {
    use serde_json::json;

    let hash = hash_with_cli("project-pw").await;
    let f = start(&[("alice", &hash), ("bob", &hash)], "").await;
    let shared_dir = tempfile::tempdir().unwrap();
    let canonical =
        std::fs::canonicalize(shared_dir.path()).unwrap().to_string_lossy().into_owned();

    let alice_login = post(&f.addr, "/auth/login", &login_body("alice", "project-pw"), "").await;
    let mut alice_ws = open_ws(&f.addr, &session_cookie_pair(&alice_login)).await;
    poll_rpc(&mut alice_ws, 1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{}}))
        .await;

    let bob_login = post(&f.addr, "/auth/login", &login_body("bob", "project-pw"), "").await;
    let mut bob_ws = open_ws(&f.addr, &session_cookie_pair(&bob_login)).await;
    poll_rpc(&mut bob_ws, 1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{}}))
        .await;

    // Alice creates a project with zero sessions.
    let created = poll_rpc(
        &mut alice_ws,
        2,
        "_cc.leafai/project/create",
        json!({"directory": canonical, "name": "Alice Alpha", "description": "Zero sessions"}),
    )
    .await;
    let alice_id = created["result"]["project"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("created project id missing: {created}"))
        .to_string();
    assert_eq!(created["result"]["project"]["owner"], "alice");
    assert_eq!(created["result"]["project"]["canonicalDir"], canonical);

    // Duplicate create for Alice is rejected.
    let dup = poll_rpc(
        &mut alice_ws,
        3,
        "_cc.leafai/project/create",
        json!({"directory": canonical, "name": "Duplicate"}),
    )
    .await;
    assert!(dup.get("error").is_some(), "expected duplicate error: {dup}");

    // Bob cannot enumerate, read, or mutate Alice's project.
    let bob_list = poll_rpc(&mut bob_ws, 2, "_cc.leafai/project/list", json!({})).await;
    assert_eq!(bob_list["result"]["projects"].as_array().unwrap().len(), 0);
    let bob_get = poll_rpc(&mut bob_ws, 3, "_cc.leafai/project/get", json!({"id": alice_id})).await;
    assert!(bob_get.get("error").is_some(), "bob must not read alice project: {bob_get}");
    let bob_upd = poll_rpc(
        &mut bob_ws,
        4,
        "_cc.leafai/project/update",
        json!({"id": alice_id, "name": "Hijacked"}),
    )
    .await;
    assert!(bob_upd.get("error").is_some(), "bob must not update alice project: {bob_upd}");

    // Alice's project is persisted on disk independently of sessions.
    let alice_list = poll_rpc(&mut alice_ws, 4, "_cc.leafai/project/list", json!({})).await;
    let rows = alice_list["result"]["projects"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "Alice Alpha");
    assert_eq!(rows[0]["revision"], 1);

    // Client-supplied owner spoofing must be ignored in favor of server auth.
    let spoof_dir = tempfile::tempdir().unwrap();
    let spoof_canon =
        std::fs::canonicalize(spoof_dir.path()).unwrap().to_string_lossy().into_owned();
    let spoofed = poll_rpc(
        &mut alice_ws,
        5,
        "_cc.leafai/project/create",
        json!({"directory": spoof_canon, "name": "Spoof Attempt", "owner": "bob"}),
    )
    .await;
    assert_eq!(spoofed["result"]["project"]["owner"], "alice");

    // Traversal and relative paths are rejected.
    for bad in ["relative/dir", "/tmp/../etc"] {
        let res = poll_rpc(
            &mut alice_ws,
            6,
            "_cc.leafai/project/create",
            json!({"directory": bad, "name": "Bad"}),
        )
        .await;
        assert!(res.get("error").is_some(), "expected error for {bad}: {res}");
    }

    // Cross-owner archive attempt is denied.
    let bob_archive = poll_rpc(
        &mut bob_ws,
        5,
        "_cc.leafai/project/update",
        json!({"id": alice_id, "archived": true}),
    )
    .await;
    assert!(bob_archive.get("error").is_some(), "bob must not archive alice project");

    // Stale revision update fails safely with conflict code.
    let updated = poll_rpc(
        &mut alice_ws,
        7,
        "_cc.leafai/project/update",
        json!({"id": alice_id, "name": "Alice v2", "expectedRevision": 1}),
    )
    .await;
    assert_eq!(updated["result"]["project"]["revision"], 2);
    let stale = poll_rpc(
        &mut alice_ws,
        8,
        "_cc.leafai/project/update",
        json!({"id": alice_id, "name": "Stale", "expectedRevision": 1}),
    )
    .await;
    assert_eq!(stale["error"]["data"]["code"], "conflict");
}

/// The real ssh, through `web.forward.proxy`. A tunnel that outlives drift keeps the remote port from
/// the drift that is started next.
#[cfg(unix)]
#[tokio::test]
async fn the_tunnel_goes_through_its_proxy_and_ends_with_drift() {
    use std::os::unix::fs::PermissionsExt;
    let Ok(path) = std::env::var("PATH") else { return };
    let Some(ssh) = std::env::split_paths(&path).map(|d| d.join("ssh")).find(|p| p.is_file())
    else {
        return;
    };
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let home = TempDir::new().unwrap();
    let hash = hash_with_cli("alice-pw").await;
    let forward = format!(
        "  forward:\n    enabled: true\n    host: relay.invalid\n    remote_port: 1\n    proxy: http://{}\n",
        proxy.local_addr().unwrap()
    );
    write_config(home.path(), &[("alice", &hash)], &forward);
    // The configuration of whoever runs the test stays out of it, and the test learns the process.
    let bin = home.path().join("bin");
    let pid_file = home.path().join("ssh.pid");
    std::fs::create_dir(&bin).unwrap();
    let script = format!(
        "#!/bin/sh\necho $$ > '{}'\nexec '{}' -F /dev/null \"$@\"\n",
        pid_file.display(),
        ssh.display()
    );
    std::fs::write(bin.join("ssh"), script).unwrap();
    std::fs::set_permissions(bin.join("ssh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{path}", bin.display());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let mut server = spawn_with_env(home.path(), &addr, &[("PATH", &path)]);

    let (mut asked, _) = timeout(IO_TIMEOUT, proxy.accept()).await.expect("no proxy used").unwrap();
    let mut head = [0; 29];
    timeout(IO_TIMEOUT, asked.read_exact(&mut head)).await.unwrap().unwrap();
    assert_eq!(&head, b"CONNECT relay.invalid:22 HTTP");
    // Not answered: ssh waits, as it does with a tunnel that is up.
    wait_ready(&addr).await;
    let ssh: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    // SAFETY: plain system calls; the server is this test's own child and has not been waited for.
    unsafe {
        assert_eq!(libc::kill(ssh, 0), 0, "ssh is running");
        libc::kill(server.id().unwrap() as i32, libc::SIGTERM);
    }
    timeout(IO_TIMEOUT, server.wait()).await.expect("drift stops").unwrap();
    // SAFETY: as above; signal 0 only asks whether the process is there.
    assert_ne!(unsafe { libc::kill(ssh, 0) }, 0, "ssh outlived drift");
}
