//! Binary-level end-to-end tests for the WebSocket transport's admission
//! layer: TLS termination (own certificate and self-signed), `Origin`
//! checking, `--trust-proxy`, and the refusal to start an unsafe listener.
//!
//! These spawn the real compiled `drift` binary and talk to it over real
//! sockets (real TLS handshakes, hand-written HTTP requests), so they cover the
//! wiring between `main.rs`'s flags, `ws_access`, `ws_tls` and `acp_ws` -- the
//! unit tests in those modules cover each rule in isolation, these prove the
//! rules are actually enforced on the wire.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::ring as ring_provider;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use tokio_tungstenite::tungstenite::Message;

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

fn write_minimal_config(home: &std::path::Path) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.yaml"),
        "default_provider: mock\n\
         providers:\n\
        \x20 mock:\n\
        \x20   type: openai-compatible\n\
        \x20   model: gpt-4o-mini\n\
        \x20   api_key: test-key\n\
        \x20   base_url: http://127.0.0.1:1\n",
    )
    .unwrap();
}

fn drift_cmd(home: &std::path::Path, extra: &[&str]) -> Command {
    let log_file = std::fs::File::create(home.join("drift-stderr.log")).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_drift"));
    cmd.args(["--log-level", "debug", "acp", "--no-session-persistence", "--loop", "__e2e_none__"])
        .args(extra)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file))
        .kill_on_drop(true);
    cmd
}

thread_local! {
    static LAST_HOME: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

fn spawn(home: &std::path::Path, extra: &[&str]) -> Child {
    LAST_HOME.with(|h| *h.borrow_mut() = Some(home.to_path_buf()));
    drift_cmd(home, extra).spawn().expect("spawn drift")
}

/// The spawned server's own log, so a readiness timeout explains itself.
fn server_log_tail() -> String {
    let Some(home) = LAST_HOME.with(|h| h.borrow().clone()) else {
        return String::from("<no server spawned>");
    };
    let log = std::fs::read_to_string(home.join("drift-stderr.log")).unwrap_or_default();
    let lines: Vec<&str> = log.lines().collect();
    lines[lines.len().saturating_sub(25)..].join("\n")
}

/// A certificate verifier that accepts anything. Test-only: these tests are
/// about drift's *server* behaviour, and a self-signed certificate is exactly
/// what `--tls-self-signed` produces, so there is no CA to validate against.
#[derive(Debug)]
struct AcceptAnyCert;

impl ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, tokio_rustls::rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    #[allow(deprecated)]
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ring_provider::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

#[allow(deprecated)]
fn tls_connector() -> TlsConnector {
    let config = ClientConfig::builder_with_provider(Arc::new(ring_provider::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCert))
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
}

/// Sends `request` (raw HTTP bytes) over plain TCP and returns the response
/// text up to EOF. The server closes after each non-upgrade response.
async fn raw_http(addr: &str, request: &str) -> String {
    let mut s = timeout(IO_TIMEOUT, TcpStream::connect(addr)).await.unwrap().unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let _ = timeout(IO_TIMEOUT, s.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).into_owned()
}

/// Same, but over TLS. Returns `Err` (rather than panicking) when the TCP or
/// TLS handshake fails, so readiness polling can treat "the listener is bound
/// but not yet accepting handshakes" as "not ready yet" instead of a failure.
async fn try_raw_https(addr: &str, request: &str) -> std::io::Result<String> {
    let tcp = timeout(IO_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| std::io::Error::other("connect timed out"))??;
    let name = ServerName::try_from("localhost").unwrap();
    let mut s = timeout(IO_TIMEOUT, tls_connector().connect(name, tcp))
        .await
        .map_err(|_| std::io::Error::other("TLS handshake timed out"))??;
    s.write_all(request.as_bytes()).await?;
    let mut buf = Vec::new();
    let _ = timeout(IO_TIMEOUT, s.read_to_end(&mut buf)).await;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn ws_request(host: &str, origin: Option<&str>, extra_headers: &str) -> String {
    let origin_line = origin.map(|o| format!("Origin: {o}\r\n")).unwrap_or_default();
    format!(
        "GET /acp HTTP/1.1\r\nHost: {host}\r\n{origin_line}{extra_headers}\
         Upgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
}

fn status_line(response: &str) -> &str {
    response.lines().next().unwrap_or("")
}

/// Polls until the server answers `/status` over plain HTTP.
async fn wait_ready_http(addr: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        if TcpStream::connect(addr).await.is_ok() {
            let r = raw_http(addr, &format!("GET /status HTTP/1.1\r\nHost: {addr}\r\n\r\n")).await;
            if r.contains("200 OK") {
                return;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "server never came up at {addr}\n--- server log ---\n{}",
            server_log_tail()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Polls until the server completes a TLS handshake and answers `/status`.
async fn wait_ready_https(addr: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let req = format!("GET /status HTTP/1.1\r\nHost: {addr}\r\n\r\n");
        if let Ok(r) = try_raw_https(addr, &req).await
            && r.contains("200 OK")
        {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "TLS server never came up at {addr}\n--- server log ---\n{}",
            server_log_tail()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Runs the drift binary to completion and returns (exit success, stderr).
async fn run_to_exit(home: &std::path::Path, extra: &[&str]) -> (bool, String) {
    let mut child = drift_cmd(home, extra).spawn().expect("spawn drift");
    let status =
        timeout(Duration::from_secs(30), child.wait()).await.expect("drift did not exit").unwrap();
    let stderr = std::fs::read_to_string(home.join("drift-stderr.log")).unwrap_or_default();
    (status.success(), stderr)
}

// ---------------------------------------------------------------------------
// TLS
// ---------------------------------------------------------------------------

#[tokio::test]
async fn self_signed_tls_serves_status_and_a_working_websocket() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let _server = spawn(home.path(), &["--listen", &addr, "--tls-self-signed"]);
    wait_ready_https(&addr).await;

    // The certificate was generated under the (isolated) HOME, owner-only.
    assert!(home.path().join(".drift/tls/cert.pem").is_file());
    assert!(home.path().join(".drift/tls/key.pem").is_file());

    // A full WebSocket + ACP `initialize` round trip over TLS.
    let tcp = TcpStream::connect(&addr).await.unwrap();
    let tls =
        tls_connector().connect(ServerName::try_from("localhost").unwrap(), tcp).await.unwrap();
    let port = addr.split(':').next_back().unwrap();
    let (mut ws, resp) = timeout(
        IO_TIMEOUT,
        tokio_tungstenite::client_async(format!("wss://localhost:{port}/acp"), tls),
    )
    .await
    .expect("handshake timed out")
    .expect("wss handshake failed");
    assert_eq!(resp.status().as_u16(), 101);

    ws.send(Message::text(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})
            .to_string(),
    ))
    .await
    .unwrap();
    let reply = timeout(IO_TIMEOUT, async {
        loop {
            if let Some(Ok(Message::Text(t))) = ws.next().await
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(&t)
                && v.get("id") == Some(&json!(1))
            {
                return v;
            }
        }
    })
    .await
    .expect("no initialize reply over wss");
    assert!(reply["result"]["protocolVersion"].is_number(), "got: {reply}");
}

#[tokio::test]
async fn plain_http_on_a_tls_port_is_not_served() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let _server = spawn(home.path(), &["--listen", &addr, "--tls-self-signed"]);
    wait_ready_https(&addr).await;

    let r = raw_http(&addr, &format!("GET /status HTTP/1.1\r\nHost: {addr}\r\n\r\n")).await;
    assert!(
        !r.contains("200 OK") && !r.contains("drift-acp"),
        "a plaintext request must not be answered on a TLS listener, got: {r:?}"
    );
}

#[tokio::test]
async fn self_signed_certificate_is_stable_across_restarts() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());

    let read_cert = || std::fs::read(home.path().join(".drift/tls/cert.pem")).unwrap();

    let addr1 = format!("127.0.0.1:{}", free_port().await);
    let first = {
        let _s = spawn(home.path(), &["--listen", &addr1, "--tls-self-signed"]);
        wait_ready_https(&addr1).await;
        read_cert()
    };
    let addr2 = format!("127.0.0.1:{}", free_port().await);
    let _s2 = spawn(home.path(), &["--listen", &addr2, "--tls-self-signed"]);
    wait_ready_https(&addr2).await;
    assert_eq!(first, read_cert(), "restart must reuse the pinned certificate");
}

#[tokio::test]
async fn startup_logs_the_certificate_fingerprint() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let _server = spawn(home.path(), &["--listen", &addr, "--tls-self-signed"]);
    wait_ready_https(&addr).await;
    // tracing output goes to `~/.drift/drift.log` (see `log_writer`), not
    // stderr; only fatal startup errors are printed to stderr by `main`.
    let log = std::fs::read_to_string(home.path().join(".drift/drift.log")).unwrap_or_default();
    assert!(log.contains("SHA-256 fingerprint"), "operators need the fingerprint to pin it: {log}");
}

// ---------------------------------------------------------------------------
// Origin
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cross_site_origin_is_rejected_before_any_websocket_upgrade() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let _server = spawn(home.path(), &["--listen", &addr]);
    wait_ready_http(&addr).await;

    let r = raw_http(&addr, &ws_request(&addr, Some("https://evil.example.org"), "")).await;
    assert!(status_line(&r).contains("403"), "got: {r:?}");
    assert!(!r.contains("101"), "no upgrade for a foreign origin");
}

#[tokio::test]
async fn origin_null_is_rejected() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let _server = spawn(home.path(), &["--listen", &addr]);
    wait_ready_http(&addr).await;

    let r = raw_http(&addr, &ws_request(&addr, Some("null"), "")).await;
    assert!(status_line(&r).contains("403"), "got: {r:?}");
}

#[tokio::test]
async fn same_host_origin_is_accepted_by_default() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let _server = spawn(home.path(), &["--listen", &addr]);
    wait_ready_http(&addr).await;

    let r = raw_http(&addr, &ws_request(&addr, Some(&format!("http://{addr}")), "")).await;
    assert!(status_line(&r).contains("101"), "the page's own host must be allowed, got: {r:?}");
}

#[tokio::test]
async fn request_without_origin_is_accepted_for_non_browser_clients() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let _server = spawn(home.path(), &["--listen", &addr]);
    wait_ready_http(&addr).await;

    let r = raw_http(&addr, &ws_request(&addr, None, "")).await;
    assert!(status_line(&r).contains("101"), "CLI/desktop ACP clients send no Origin, got: {r:?}");
}

#[tokio::test]
async fn explicit_allow_origin_admits_listed_and_rejects_unlisted() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let _server =
        spawn(home.path(), &["--listen", &addr, "--allow-origin", "https://drift.example.com"]);
    wait_ready_http(&addr).await;

    let ok = raw_http(&addr, &ws_request(&addr, Some("https://drift.example.com"), "")).await;
    assert!(status_line(&ok).contains("101"), "got: {ok:?}");
    // Same host as the listener, but not on the explicit list: with an
    // explicit allow-list the same-host shortcut no longer applies.
    let bad = raw_http(&addr, &ws_request(&addr, Some(&format!("http://{addr}")), "")).await;
    assert!(status_line(&bad).contains("403"), "got: {bad:?}");
}

#[tokio::test]
async fn origin_is_checked_before_the_token_so_probes_learn_nothing() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let _server = spawn(home.path(), &["--listen", &addr, "--listen-secret", "s3cret"]);
    wait_ready_http(&addr).await;

    // Foreign origin + WRONG token and foreign origin + RIGHT token must be
    // indistinguishable: both 403, never 401 (which would confirm "origin ok,
    // token wrong") and never 101.
    let wrong = raw_http(
        &addr,
        &ws_request(&addr, Some("https://evil.example.org"), "").replace("/acp", "/acp?token=nope"),
    )
    .await;
    let right = raw_http(
        &addr,
        &ws_request(&addr, Some("https://evil.example.org"), "")
            .replace("/acp", "/acp?token=s3cret"),
    )
    .await;
    assert!(status_line(&wrong).contains("403"), "got: {wrong:?}");
    assert!(status_line(&right).contains("403"), "got: {right:?}");
}

// ---------------------------------------------------------------------------
// Listen-safety refusals
// ---------------------------------------------------------------------------

/// The strict rules apply once any option introduced with the web transport is
/// used. `--allow-origin` is one, so this is a remote bind with no TLS that is
/// not a bare legacy invocation.
#[tokio::test]
async fn remote_bind_without_tls_is_refused_once_a_web_option_is_used() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let port = free_port().await;
    let (ok, stderr) = run_to_exit(
        home.path(),
        &[
            "--listen",
            &format!("0.0.0.0:{port}"),
            "--listen-secret",
            "s3cret",
            "--allow-origin",
            "https://drift.example.com",
        ],
    )
    .await;
    assert!(!ok, "must refuse to start");
    assert!(stderr.contains("without TLS"), "got: {stderr}");
    assert!(
        TcpStream::connect(format!("127.0.0.1:{port}")).await.is_err(),
        "nothing may be listening after a refusal"
    );
}

/// The compatibility promise: a bare `--listen <remote> --listen-secret ...`, as
/// earlier releases accepted, still starts -- with a warning, not silently.
#[cfg(not(feature = "web"))]
#[tokio::test]
async fn a_bare_legacy_remote_listen_still_starts_and_warns() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let port = free_port().await;
    let addr = format!("0.0.0.0:{port}");
    let _server = spawn(home.path(), &["--listen", &addr, "--listen-secret", "s3cret"]);
    wait_ready_http(&format!("127.0.0.1:{port}")).await;
    let stderr = std::fs::read_to_string(home.path().join("drift-stderr.log")).unwrap();
    assert!(stderr.contains("warning:") && stderr.contains("unencrypted"), "got: {stderr}");
    assert!(!stderr.contains("no --listen-secret"), "a secret was given: {stderr}");
}

#[cfg(not(feature = "web"))]
#[tokio::test]
async fn a_bare_legacy_remote_listen_without_a_secret_warns_about_that_too() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let port = free_port().await;
    let addr = format!("0.0.0.0:{port}");
    let _server = spawn(home.path(), &["--listen", &addr]);
    wait_ready_http(&format!("127.0.0.1:{port}")).await;
    let stderr = std::fs::read_to_string(home.path().join("drift-stderr.log")).unwrap();
    assert!(
        stderr.contains("unencrypted") && stderr.contains("no --listen-secret"),
        "got: {stderr}"
    );
}

/// A build that serves the bundled UI is a web deployment: a bare remote bind is
/// refused there, because the UI and its login would cross the network in clear.
#[cfg(feature = "web")]
#[tokio::test]
async fn a_build_that_serves_the_web_ui_refuses_a_bare_remote_listen() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let port = free_port().await;
    let (ok, stderr) = run_to_exit(
        home.path(),
        &["--listen", &format!("0.0.0.0:{port}"), "--listen-secret", "s3cret"],
    )
    .await;
    assert!(!ok, "must refuse to start");
    assert!(stderr.contains("without TLS"), "got: {stderr}");
}

#[tokio::test]
async fn remote_bind_with_tls_but_no_secret_is_refused() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let port = free_port().await;
    let (ok, stderr) =
        run_to_exit(home.path(), &["--listen", &format!("0.0.0.0:{port}"), "--tls-self-signed"])
            .await;
    assert!(!ok, "must refuse to start");
    assert!(stderr.contains("--listen-secret"), "got: {stderr}");
}

#[tokio::test]
async fn invalid_trust_proxy_entry_is_rejected_with_the_offending_value() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let port = free_port().await;
    let (ok, stderr) = run_to_exit(
        home.path(),
        &["--listen", &format!("127.0.0.1:{port}"), "--trust-proxy", "10.0.0.0/8,banana"],
    )
    .await;
    assert!(!ok);
    assert!(stderr.contains("banana"), "got: {stderr}");
}

#[tokio::test]
async fn remote_bind_behind_a_declared_proxy_with_a_secret_is_allowed() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let port = free_port().await;
    let addr = format!("0.0.0.0:{port}");
    let _server = spawn(
        home.path(),
        &["--listen", &addr, "--listen-secret", "s3cret", "--trust-proxy", "10.0.0.0/8"],
    );
    wait_ready_http(&format!("127.0.0.1:{port}")).await;
}

#[tokio::test]
async fn loopback_bind_with_no_flags_still_works_as_before() {
    let home = TempDir::new().unwrap();
    write_minimal_config(home.path());
    let addr = format!("127.0.0.1:{}", free_port().await);
    let _server = spawn(home.path(), &["--listen", &addr]);
    wait_ready_http(&addr).await;
}
