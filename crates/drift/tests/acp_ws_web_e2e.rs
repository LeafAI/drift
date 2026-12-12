//! Binary-level end-to-end tests for serving the bundled browser UI.
//!
//! A real `drift acp --listen` built with the `web` feature, and plain HTTP
//! requests over a real socket: the page and its assets are served with the
//! strict headers, caching and compression behave, traversal is refused, and --
//! the part that must not regress -- the WebSocket on the same listener still
//! works and `/status` is untouched.

use std::process::Stdio;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

async fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    const LOW: u16 = 10_000;
    const SPAN: u16 = 20_000;
    static NEXT: AtomicU16 = AtomicU16::new(11_000);
    loop {
        let step = NEXT.fetch_add(1, Ordering::Relaxed);
        let offset = (std::process::id() as u16).wrapping_mul(97).wrapping_add(step) % SPAN;
        let port = LOW + offset;
        if TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            return port;
        }
    }
}

struct Rig {
    _home: TempDir,
    addr: String,
    _server: Child,
}

async fn rig(extra_args: &[&str]) -> Rig {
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
    let server = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--no-session-persistence", "--loop", "__e2e_none__"])
        .args(["--listen", &addr])
        .args(extra_args)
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
    Rig { _home: home, addr, _server: server }
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Sends a raw request and parses the response. Raw, not `reqwest`: this needs
/// byte-exact control of the request line and headers, and must see headers a
/// client library would hide or reinterpret (and must not auto-decompress).
async fn request(addr: &str, method: &str, path: &str, extra: &str) -> Resp {
    let mut s = timeout(Duration::from_secs(10), TcpStream::connect(addr)).await.unwrap().unwrap();
    s.write_all(
        format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{extra}Connection: close\r\n\r\n")
            .as_bytes(),
    )
    .await
    .unwrap();
    let mut buf = Vec::new();
    let _ = timeout(Duration::from_secs(10), s.read_to_end(&mut buf)).await;
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n").map_or(buf.len(), |i| i + 4);
    let head = String::from_utf8_lossy(&buf[..split]).into_owned();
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
    Resp { status, headers, body: buf[split..].to_vec() }
}

async fn get(addr: &str, path: &str) -> Resp {
    request(addr, "GET", path, "").await
}

/// The `/assets/...` URLs the shell references.
fn referenced_assets(shell: &str) -> Vec<String> {
    shell.split(['"', '\'']).filter(|s| s.starts_with("/assets/")).map(String::from).collect()
}

// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_documents_and_app_shell_are_served_over_plain_http() {
    let r = rig(&[]).await;
    let home = get(&r.addr, "/").await;
    assert_eq!(home.status, 200);
    assert!(home.text().contains("Purpose of drift"));
    assert!(!home.text().contains("<div id=\"root\">"));
    let privacy = get(&r.addr, "/privacy").await;
    assert_eq!(privacy.status, 200);
    assert!(privacy.text().contains("drift privacy policy"));
    let page = get(&r.addr, "/app").await;
    assert_eq!(page.status, 200);
    assert_eq!(page.header("content-type"), Some("text/html; charset=utf-8"));
    assert!(page.text().contains("<div id=\"root\">"), "{}", page.text());
    assert_eq!(
        page.header("content-length").and_then(|v| v.parse::<usize>().ok()),
        Some(page.body.len()),
        "Content-Length must match the body"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_asset_the_shell_references_is_served_with_the_right_type() {
    let r = rig(&[]).await;
    let shell = get(&r.addr, "/app").await.text();
    let assets = referenced_assets(&shell);
    assert!(!assets.is_empty(), "the shell references nothing: {shell}");
    for a in assets {
        let resp = get(&r.addr, &a).await;
        assert_eq!(resp.status, 200, "{a}");
        let want = if a.ends_with(".js") {
            "text/javascript; charset=utf-8"
        } else if a.ends_with(".svg") {
            "image/svg+xml"
        } else {
            "text/css; charset=utf-8"
        };
        assert_eq!(resp.header("content-type"), Some(want), "{a}");
        assert!(!resp.body.is_empty(), "{a} was empty");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pages_and_errors_carry_the_strict_security_headers() {
    let r = rig(&[]).await;
    for path in ["/", "/chat/123", "/assets/missing.js", "/../etc/passwd"] {
        let resp = get(&r.addr, path).await;
        let csp =
            resp.header("content-security-policy").unwrap_or_else(|| panic!("no CSP on {path}"));
        assert!(csp.contains("script-src 'self'") && !csp.contains("unsafe-inline"), "{csp}");
        assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
        assert_eq!(resp.header("x-content-type-options"), Some("nosniff"), "{path}");
        assert_eq!(resp.header("referrer-policy"), Some("no-referrer"), "{path}");
        assert_eq!(resp.header("x-frame-options"), Some("DENY"), "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn traversal_attempts_are_refused_and_never_read_the_filesystem() {
    let r = rig(&[]).await;
    for path in [
        "/../../etc/passwd",
        "/assets/..%2f..%2f..%2fetc/passwd",
        "/%2e%2e/%2e%2e/etc/passwd",
        "/assets/%2e%2e/index.html",
        "//etc/passwd",
        "/assets/..\\..\\etc\\passwd",
    ] {
        let resp = get(&r.addr, path).await;
        assert_eq!(resp.status, 400, "{path}");
        assert!(!resp.text().contains("root:"), "{path} leaked a file");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_asset_is_a_404_and_a_client_route_gets_the_shell() {
    let r = rig(&[]).await;
    assert_eq!(get(&r.addr, "/assets/nope.js").await.status, 404);
    let route = get(&r.addr, "/chat/20261008").await;
    assert_eq!(route.status, 200);
    assert!(route.text().contains("<div id=\"root\">"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caching_etag_revalidation_and_compression_work_over_the_wire() {
    let r = rig(&[]).await;
    let shell = get(&r.addr, "/app").await;
    assert_eq!(shell.header("cache-control"), Some("no-cache"));
    let js = referenced_assets(&shell.text()).into_iter().find(|a| a.ends_with(".js")).unwrap();

    let plain = get(&r.addr, &js).await;
    assert_eq!(plain.header("cache-control"), Some("public, max-age=31536000, immutable"));
    assert!(plain.header("content-encoding").is_none());
    let etag = plain.header("etag").expect("etag").to_string();

    let gz = request(&r.addr, "GET", &js, "Accept-Encoding: gzip\r\n").await;
    assert_eq!(gz.header("content-encoding"), Some("gzip"));
    assert!(gz.body.len() < plain.body.len(), "{} !< {}", gz.body.len(), plain.body.len());
    assert_eq!(&gz.body[..2], &[0x1f, 0x8b], "not a gzip stream");
    // And it really is the same file.
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&gz.body[..]), &mut decoded)
        .unwrap();
    assert_eq!(decoded, plain.body);

    let not_modified = request(&r.addr, "GET", &js, &format!("If-None-Match: {etag}\r\n")).await;
    assert_eq!(not_modified.status, 304);
    assert!(not_modified.body.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn head_returns_the_headers_and_length_but_no_body() {
    let r = rig(&[]).await;
    let get_resp = get(&r.addr, "/").await;
    let head = request(&r.addr, "HEAD", "/", "").await;
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());
    assert_eq!(head.header("content-length"), Some(get_resp.body.len().to_string().as_str()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_and_other_methods_are_not_served_pages() {
    let r = rig(&[]).await;
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        let resp = request(&r.addr, method, "/", "Content-Length: 0\r\n").await;
        assert_ne!(resp.status, 200, "{method} / must not return the page");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_is_untouched_and_the_websocket_still_works_on_the_same_listener() {
    let r = rig(&[]).await;
    let status = get(&r.addr, "/status").await;
    assert_eq!(status.status, 200);
    assert!(status.text().contains("drift-acp"), "{}", status.text());

    let (mut ws, resp) = timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(format!("ws://{}/acp", r.addr)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(resp.status().as_u16(), 101);
    ws.send(Message::text(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize",
               "params":{"protocolVersion":1,"clientCapabilities":{}}})
        .to_string(),
    ))
    .await
    .unwrap();
    let reply = timeout(Duration::from_secs(10), async {
        loop {
            if let Some(Ok(Message::Text(t))) = ws.next().await
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(&t)
                && v["id"] == json!(1)
            {
                return v;
            }
        }
    })
    .await
    .unwrap();
    assert!(reply["result"]["protocolVersion"].is_number(), "{reply}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_websocket_upgrade_to_the_root_path_is_not_answered_with_the_page() {
    // A client may open its socket at `/`. `Upgrade: websocket` must win over
    // "this is a page request", or such a client would get HTML instead of 101.
    let r = rig(&[]).await;
    let (_ws, resp) = timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(format!("ws://{}/", r.addr)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(resp.status().as_u16(), 101);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cross_site_origin_is_refused_before_any_page_is_served() {
    let r = rig(&[]).await;
    let resp = request(&r.addr, "GET", "/", "Origin: https://evil.example.org\r\n").await;
    assert_eq!(resp.status, 403, "pages sit behind the same Origin check as the socket");
    assert!(!resp.text().contains("<div id"), "the page must not be served to a foreign origin");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_same_origin_browser_navigation_is_served() {
    let r = rig(&[]).await;
    let origin = format!("Origin: http://{}\r\n", r.addr);
    assert_eq!(request(&r.addr, "GET", "/", &origin).await.status, 200);
}

// ---------------------------------------------------------------------------
// Real browser (opt-in: `cargo test -p drift --features web -- --ignored`)
// ---------------------------------------------------------------------------

/// A Chrome/Chromium binary, from `DRIFT_TEST_CHROME` or the usual places.
fn find_chrome() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var_os("DRIFT_TEST_CHROME") {
        return Some(p.into());
    }
    [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ]
    .iter()
    .map(std::path::PathBuf::from)
    .find(|p| p.is_file())
}

/// Loads `url` in headless Chrome and returns `(rendered DOM, stderr log)`.
///
/// `--dump-dom` prints the DOM *after* scripts have run, and `--enable-logging`
/// carries console errors, including "Refused to ..." when the CSP blocks
/// something. A throwaway profile keeps it from touching the user's own.
///
/// Chrome is not waited on to exit: on macOS its background updater helpers keep
/// the process alive long after the DOM has been printed. Output goes to files,
/// the DOM is read as soon as it is complete, and the whole process group is
/// then killed so nothing is left behind.
async fn chrome_dom(chrome: &std::path::Path, url: &str) -> (String, String) {
    let profile = TempDir::new().unwrap();
    let out_path = profile.path().join("dom.html");
    let err_path = profile.path().join("chrome.log");
    let mut child = Command::new(chrome)
        .args([
            "--headless=new",
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-extensions",
            "--disable-component-update",
            "--disable-background-networking",
            "--disable-sync",
            "--enable-logging=stderr",
            "--v=0",
            "--virtual-time-budget=6000",
            "--dump-dom",
        ])
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .arg(url)
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&out_path).unwrap())
        .stderr(std::fs::File::create(&err_path).unwrap())
        .kill_on_drop(true)
        .spawn()
        .expect("could not run chrome");

    // `--dump-dom` ends its output with the closing </html>.
    let deadline = std::time::Instant::now() + Duration::from_secs(45);
    let dom = loop {
        let dom = std::fs::read_to_string(&out_path).unwrap_or_default();
        if dom.contains("</html>") {
            break dom;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "chrome never printed a DOM; log:\n{}",
            std::fs::read_to_string(&err_path).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    // Let late console lines land, then stop the browser.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let _ = child.kill().await;
    let log = std::fs::read_to_string(&err_path).unwrap_or_default();
    (dom, log)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome; run with --ignored"]
async fn a_real_browser_runs_the_bundle_under_the_strict_csp() {
    let Some(chrome) = find_chrome() else {
        eprintln!("skipping: no Chrome/Chromium found (set DRIFT_TEST_CHROME)");
        return;
    };
    let r = rig(&[]).await;
    let (dom, log) = chrome_dom(&chrome, &format!("http://{}/app", r.addr)).await;

    // The shell is an empty `<div id="root">`; the sidebar brand and the "select
    // a session" hint exist only if the script was fetched, was allowed to run by
    // the CSP, and rendered React.
    assert!(
        dom.contains("class=\"sidebar\"") && dom.contains("Select a session"),
        "the app did not render; DOM was:\n{dom}\n\nlog:\n{log}"
    );
    let violations: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("Content Security Policy") || l.contains("Refused to"))
        .collect();
    assert!(violations.is_empty(), "the page violates its own CSP: {violations:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome; run with --ignored"]
async fn a_real_browser_loads_a_client_side_route_through_the_shell() {
    let Some(chrome) = find_chrome() else {
        eprintln!("skipping: no Chrome/Chromium found (set DRIFT_TEST_CHROME)");
        return;
    };
    let r = rig(&[]).await;
    let (dom, _) = chrome_dom(&chrome, &format!("http://{}/chat/20261008", r.addr)).await;
    assert!(dom.contains("class=\"sidebar\""), "a deep link must reach the app:\n{dom}");
}
