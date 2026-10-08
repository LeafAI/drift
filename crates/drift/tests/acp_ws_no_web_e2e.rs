//! A drift built WITHOUT the `web` feature serves no pages at all.
//!
//! The browser UI is optional. A default build must behave exactly as it did
//! before the UI existed: a plain `GET /` gets no HTTP answer (the connection is
//! closed, as it always was), `/status` and the WebSocket are untouched, and no
//! UI code or assets are linked in.
#![cfg(not(feature = "web"))]

use std::process::Stdio;
use std::time::Duration;

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::timeout;

async fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(13_000);
    loop {
        let step = NEXT.fetch_add(1, Ordering::Relaxed);
        let port =
            20_000 + ((std::process::id() as u16).wrapping_mul(97).wrapping_add(step) % 20_000);
        if TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            return port;
        }
    }
}

async fn start() -> (TempDir, String, Child) {
    let home = TempDir::new().unwrap();
    let dir = home.path().join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.yaml"),
        "default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    model: m\n    \
         api_key: k\n    base_url: http://127.0.0.1:1\n",
    )
    .unwrap();
    let addr = format!("127.0.0.1:{}", free_port().await);
    let child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--no-session-persistence", "--loop", "__e2e_none__"])
        .args(["--listen", &addr])
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while reqwest::get(format!("http://{addr}/status")).await.is_err() {
        assert!(std::time::Instant::now() < deadline, "server never came up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (home, addr, child)
}

async fn raw_get(addr: &str, path: &str) -> String {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await
    .unwrap();
    let mut buf = Vec::new();
    let _ = timeout(Duration::from_secs(5), s.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_default_build_serves_no_page_assets_or_shell() {
    let (_home, addr, _child) = start().await;
    for path in ["/", "/index.html", "/assets/index.js", "/chat/1"] {
        let resp = raw_get(&addr, path).await;
        assert!(
            !resp.contains("<div id") && !resp.contains("200 OK"),
            "{path} was answered with a page by a build that has no UI: {resp:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_is_unchanged_in_a_default_build() {
    let (_home, addr, _child) = start().await;
    let resp = raw_get(&addr, "/status").await;
    assert!(resp.contains("200 OK") && resp.contains("drift-acp"), "{resp}");
}
