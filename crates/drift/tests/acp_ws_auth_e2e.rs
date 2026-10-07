//! Binary-level end-to-end tests for cookie login on the WebSocket transport.
//!
//! These start the real `drift` binary with a `web.auth.users` table, perform
//! real HTTP `POST /auth/login` requests, and use the cookie that comes back
//! to open (or fail to open) a real WebSocket -- so they prove the user table,
//! session store, CSRF gate, throttling, audit log and WebSocket admission are
//! actually wired together, not just correct in isolation.

use std::process::Stdio;
use std::time::Duration;

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::timeout;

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
    const LOW: u16 = 20_000;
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

fn spawn(home: &std::path::Path, addr: &str) -> Child {
    let log = std::fs::File::create(home.join("drift-stderr.log")).unwrap();
    Command::new(env!("CARGO_BIN_EXE_drift"))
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
    let home = TempDir::new().unwrap();
    write_config(home.path(), users, extra_cfg);
    let addr = format!("127.0.0.1:{}", free_port().await);
    let server = spawn(home.path(), &addr);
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
async fn shared_token_is_not_a_side_door_when_users_are_configured() {
    // `--listen-secret` + a user table: the cookie is the only way in.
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
    assert_eq!(ws_status(&addr, None, "?token=s3cret").await, 401, "token must no longer admit");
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
