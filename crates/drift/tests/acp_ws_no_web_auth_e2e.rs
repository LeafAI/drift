//! A drift built WITHOUT the `web-auth` feature must not pretend to have login.
//!
//! The one outcome that must not happen quietly is an operator configuring
//! `web.auth.users`, believing the server is protected, and getting a server
//! that serves everyone. These run only against a default build; the feature
//! build is covered by `acp_ws_auth_e2e`.
#![cfg(not(feature = "web-auth"))]

use std::process::Stdio;
use std::time::Duration;

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::time::timeout;

fn config(home: &std::path::Path, extra: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let yaml = format!(
        "default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    \
         model: gpt-4o-mini\n    api_key: test-key\n    base_url: http://127.0.0.1:1\n{extra}"
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

fn port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(0);
    21_000
        + ((std::process::id() as u16)
            .wrapping_mul(131)
            .wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed))
            % 15_000)
}

fn drift(home: &std::path::Path, args: &[&str], log: &std::path::Path) -> tokio::process::Child {
    Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(args)
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(log).unwrap()))
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

#[tokio::test]
async fn configured_users_without_the_feature_stop_startup_with_a_clear_reason() {
    let home = TempDir::new().unwrap();
    config(home.path(), "web:\n  auth:\n    users:\n      alice: \"$argon2id$whatever\"\n");
    let addr = format!("127.0.0.1:{}", port());
    let log = home.path().join("e.log");
    let mut child = drift(
        home.path(),
        &["acp", "--no-session-persistence", "--loop", "__e2e_none__", "--listen", &addr],
        &log,
    );
    let status = timeout(Duration::from_secs(30), child.wait()).await.unwrap().unwrap();
    assert!(!status.success(), "must refuse to serve without the login that was asked for");
    let stderr = std::fs::read_to_string(&log).unwrap();
    assert!(
        stderr.contains("web-auth") && stderr.contains("web.auth"),
        "the reason must name the feature and the setting; got: {stderr}"
    );
}

#[tokio::test]
async fn the_refusal_also_covers_a_loopback_listener() {
    // Loopback is exempt from the listen-safety rules, so this is the case a
    // check placed only there would miss.
    let home = TempDir::new().unwrap();
    config(home.path(), "web:\n  auth:\n    users:\n      bob: \"x\"\n");
    let log = home.path().join("e.log");
    let addr = format!("127.0.0.1:{}", port());
    let mut child = drift(
        home.path(),
        &["acp", "--no-session-persistence", "--loop", "__e2e_none__", "--listen", &addr],
        &log,
    );
    let status = timeout(Duration::from_secs(30), child.wait()).await.unwrap().unwrap();
    assert!(!status.success());
}

#[tokio::test]
async fn without_web_auth_in_the_config_a_default_build_serves_exactly_as_before() {
    let home = TempDir::new().unwrap();
    config(home.path(), "");
    let addr = format!("127.0.0.1:{}", port());
    let log = home.path().join("e.log");
    let _child = drift(
        home.path(),
        &["acp", "--no-session-persistence", "--loop", "__e2e_none__", "--listen", &addr],
        &log,
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(mut s) = TcpStream::connect(&addr).await {
            s.write_all(format!("GET /status HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut buf = Vec::new();
            let _ = timeout(Duration::from_secs(5), s.read_to_end(&mut buf)).await;
            if String::from_utf8_lossy(&buf).contains("200 OK") {
                break;
            }
        }
        assert!(std::time::Instant::now() < deadline, "server never came up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // And the login endpoint is not there to be probed.
    let mut s = TcpStream::connect(&addr).await.unwrap();
    s.write_all(
        format!(
            "POST /auth/login HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\n\
             X-Drift-Csrf: 1\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut buf = Vec::new();
    let _ = timeout(Duration::from_secs(5), s.read_to_end(&mut buf)).await;
    assert!(
        String::from_utf8_lossy(&buf).contains(" 404 "),
        "got {}",
        String::from_utf8_lossy(&buf)
    );
}

#[tokio::test]
async fn the_hash_password_command_does_not_exist_without_the_feature() {
    let home = TempDir::new().unwrap();
    config(home.path(), "");
    let log = home.path().join("e.log");
    let mut child = drift(home.path(), &["auth", "hash-password"], &log);
    let status = timeout(Duration::from_secs(30), child.wait()).await.unwrap().unwrap();
    assert!(!status.success(), "hash-password must be absent from a default build");
}
