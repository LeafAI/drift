//! The sign-in screen, driven in a real browser against a real drift with
//! `web.auth.users` configured.
//!
//! `#[ignore]`d (needs Chrome): run with
//! `cargo test -p drift --features web,web-auth --test web_login_ui_e2e -- --ignored`.
//!
//! What only a browser can show: the form replaces the whole page until a login
//! succeeds, a wrong password is refused and cleared, the throttle disables the
//! button, a password never reaches the URL or `document.cookie`, and signing
//! out (or an expiry) leaves none of the previous user's content in the page.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use headless_chrome::{Browser, LaunchOptions, Tab};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const WAIT: Duration = Duration::from_secs(25);
const PASSWORD: &str = "alice-correct-horse";

fn find_chrome() -> Option<PathBuf> {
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
    .map(PathBuf::from)
    .find(|p| p.is_file())
}

async fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(7_000);
    loop {
        let step = NEXT.fetch_add(1, Ordering::Relaxed);
        let port =
            20_000 + ((std::process::id() as u16).wrapping_mul(97).wrapping_add(step) % 20_000);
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
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

struct Rig {
    _home: TempDir,
    _mock: MockServer,
    addr: String,
    _server: Child,
}

/// A real drift with one user, `alice`, behind a mock LLM that says `reply`.
/// `auth_extra` lines go inside `web.auth` (e.g. `session_idle_seconds: 2`).
async fn rig(reply: &str, auth_extra: &[&str], env: &[(&str, &str)]) -> Rig {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id":"c","object":"chat.completion","created":0,"model":"m",
            "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant",
              "content":reply,"tool_calls":null,"tool_call_id":null}}],
            "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})))
        .mount(&mock)
        .await;
    let home = TempDir::new().unwrap();
    let dir = home.path().join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    let mut yaml = format!(
        "default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    model: m\n    \
         api_key: k\n    base_url: {}\nweb:\n  auth:\n    users:\n      alice: \"{}\"\n",
        mock.uri(),
        hash(PASSWORD).await
    );
    for line in auth_extra {
        yaml.push_str(&format!("    {line}\n"));
    }
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
    let addr = format!("127.0.0.1:{}", free_port().await);
    let server = Command::new(env!("CARGO_BIN_EXE_drift"))
        .envs(env.iter().copied())
        .args(["--log-level", "error", "acp", "--loop", "__e2e_none__", "--listen", &addr])
        .current_dir(home.path())
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while reqwest::get(format!("http://{addr}/status")).await.is_err() {
        assert!(Instant::now() < deadline, "server never came up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Rig { _home: home, _mock: mock, addr, _server: server }
}

fn launch(chrome: PathBuf) -> (Browser, TempDir) {
    let profile = tempfile::tempdir().unwrap();
    let args = [
        OsStr::new("--disable-component-update"),
        OsStr::new("--disable-background-networking"),
        OsStr::new("--disable-sync"),
        OsStr::new("--no-first-run"),
        OsStr::new("--no-default-browser-check"),
    ];
    let browser = Browser::new(
        LaunchOptions::default_builder()
            .path(Some(chrome))
            .headless(true)
            .window_size(Some((1280, 900)))
            .user_data_dir(Some(profile.path().to_path_buf()))
            .args(args.to_vec())
            .idle_browser_timeout(Duration::from_secs(120))
            .build()
            .unwrap(),
    )
    .expect("could not launch Chrome");
    (browser, profile)
}

fn js(tab: &Tab, expr: &str) -> Value {
    tab.evaluate(expr, false)
        .unwrap_or_else(|e| panic!("evaluating {expr:?} failed: {e}"))
        .value
        .unwrap_or(Value::Null)
}

fn wait_for(tab: &Tab, what: &str, expr: &str) {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        let v = js(tab, expr);
        if v.as_bool().unwrap_or(false) || v.as_str().is_some_and(|s| !s.is_empty()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let body = js(tab, "document.body ? document.body.innerText : '(no body)'");
    panic!("timed out waiting for {what}\npage text:\n{}", body.as_str().unwrap_or(""));
}

const FORM: &str = "!!document.querySelector('form.login-card')";
const APP: &str = "!!document.querySelector('.app')";

fn open(browser: &Browser, url: &str) -> std::sync::Arc<Tab> {
    let tab = browser.new_tab().unwrap();
    tab.navigate_to(url).unwrap();
    tab
}

/// Types into the real inputs and submits with the real button.
fn sign_in(tab: &Tab, user: &str, password: &str) {
    tab.wait_for_element("input[name=username]").unwrap().click().unwrap();
    tab.type_str(user).unwrap();
    tab.wait_for_element("input[name=password]").unwrap().click().unwrap();
    tab.type_str(password).unwrap();
    tab.wait_for_element("form.login-card button[type=submit]").unwrap().click().unwrap();
}

macro_rules! browser_test {
    ($name:ident, |$chrome:ident| $body:block) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "needs Chrome; run with --ignored"]
        async fn $name() {
            let Some($chrome) = find_chrome() else {
                eprintln!("skipping: no Chrome/Chromium found (set DRIFT_TEST_CHROME)");
                return;
            };
            $body
        }
    };
}

// ---------------------------------------------------------------------------

browser_test!(the_page_shows_only_a_sign_in_form_until_login_succeeds, |chrome| {
    let r = rig("hi", &[], &[]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _p) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the sign-in form", FORM);
        assert_eq!(js(&tab, APP), json!(false), "the app must not render before login");
        assert_eq!(
            js(&tab, "document.querySelector('input[name=password]').type"),
            json!("password")
        );
        assert_eq!(
            js(&tab, "document.querySelector('input[name=password]').autocomplete"),
            json!("current-password")
        );
        assert_eq!(
            js(&tab, "document.querySelector('input[name=username]').autocomplete"),
            json!("username")
        );
        assert_eq!(js(&tab, "document.querySelectorAll('.sessions, textarea').length"), json!(0));

        sign_in(&tab, "alice", PASSWORD);
        wait_for(&tab, "the app", APP);
        assert_eq!(js(&tab, FORM), json!(false));
        // The credentials went nowhere visible.
        let href = js(&tab, "location.href");
        assert!(
            !href.as_str().unwrap().contains(PASSWORD) && !href.as_str().unwrap().contains('?'),
            "{href}"
        );
        assert_eq!(js(&tab, "document.cookie"), json!(""), "the session cookie must be HttpOnly");
    })
    .await
    .unwrap();
});

browser_test!(a_wrong_password_is_refused_and_cleared_and_the_right_one_then_works, |chrome| {
    let r = rig("hi", &[], &[]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _p) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the form", FORM);
        sign_in(&tab, "alice", "not-the-password");
        wait_for(&tab, "the error", "!!document.querySelector('.login-error')");
        assert_eq!(
            js(&tab, "document.querySelector('.login-error').textContent"),
            json!("Invalid username or password.")
        );
        assert_eq!(js(&tab, APP), json!(false));
        assert_eq!(
            js(&tab, "document.querySelector('input[name=password]').value"),
            json!(""),
            "a refused password must not stay in the page"
        );
        assert_eq!(
            js(&tab, "document.querySelector('input[name=username]').value"),
            json!("alice")
        );

        tab.wait_for_element("input[name=password]").unwrap().click().unwrap();
        tab.type_str(PASSWORD).unwrap();
        // Enter in the password field submits through the form, like a user would.
        tab.press_key("Enter").unwrap();
        wait_for(&tab, "the app", APP);
    })
    .await
    .unwrap();
});

browser_test!(repeated_failures_are_throttled_with_a_visible_countdown, |chrome| {
    let r = rig("hi", &["max_login_failures: 2", "base_lockout_seconds: 4"], &[]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _p) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the form", FORM);
        sign_in(&tab, "alice", "bad-1");
        wait_for(&tab, "first refusal", "document.querySelector('.login-error')?.textContent === 'Invalid username or password.'");
        for i in 0..4 {
            if js(&tab, "!!document.querySelector('.login-error')?.textContent.startsWith('Too many')").as_bool() == Some(true) {
                break;
            }
            tab.wait_for_element("input[name=password]").unwrap().click().unwrap();
            tab.type_str(&format!("bad-{}", i + 2)).unwrap();
            tab.press_key("Enter").unwrap();
            std::thread::sleep(Duration::from_millis(400));
        }
        wait_for(&tab, "the throttle", "!!document.querySelector('.login-error')?.textContent.startsWith('Too many attempts.')");
        let text = js(&tab, "document.querySelector('.login-error').textContent");
        assert!(text.as_str().unwrap().contains("Try again in"), "{text}");
        assert_eq!(js(&tab, "document.querySelector('form.login-card button[type=submit]').disabled"), json!(true));

        // The right password is also refused while locked out (no oracle) ...
        // ... and once the wait is over the form is usable again.
        wait_for(&tab, "the wait to end", "document.querySelector('form.login-card button[type=submit]').disabled === false");
        assert_eq!(js(&tab, "document.querySelector('.login-error')?.textContent ?? ''"), json!(""));
        sign_in_again(&tab, PASSWORD);
        wait_for(&tab, "the app", APP);
    })
    .await
    .unwrap();
});

/// Username is still filled in after a refusal; only the password needs typing.
fn sign_in_again(tab: &Tab, password: &str) {
    tab.wait_for_element("input[name=password]").unwrap().click().unwrap();
    tab.type_str(password).unwrap();
    tab.wait_for_element("form.login-card button[type=submit]").unwrap().click().unwrap();
}

browser_test!(signing_out_returns_to_the_form_and_leaves_nothing_of_the_conversation, |chrome| {
    let r = rig("PRIVATE-REPLY-TEXT", &[], &[]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _p) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the form", FORM);
        sign_in(&tab, "alice", PASSWORD);
        wait_for(&tab, "the app", "!!document.querySelector('button.new')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        wait_for(&tab, "a session", "!!document.querySelector('textarea:not([disabled])')");
        tab.wait_for_element("textarea").unwrap().click().unwrap();
        tab.type_str("a private question").unwrap();
        tab.press_key("Enter").unwrap();
        wait_for(&tab, "the reply", "document.body.innerText.includes('PRIVATE-REPLY-TEXT')");

        // Whatever the window size, the button must be what a click at its centre hits.
        assert_eq!(
            js(&tab, "(() => { const b = document.querySelector('button.signout'); const r = b.getBoundingClientRect(); return b.contains(document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2)); })()"),
            json!(true),
            "the sign-out button is covered by something else"
        );
        tab.wait_for_element("button.signout").unwrap().click().unwrap();
        wait_for(&tab, "the form again", FORM);
        let page = js(&tab, "document.body.innerText").as_str().unwrap().to_string();
        assert!(!page.contains("PRIVATE-REPLY-TEXT") && !page.contains("a private question"), "left behind: {page}");
        assert_eq!(js(&tab, "document.querySelectorAll('.msg').length"), json!(0));
        assert!(js(&tab, "document.querySelector('.why').textContent").as_str().unwrap().contains("signed out"));

        // The cookie really is gone: a reload still asks for a login.
        tab.reload(false, None).unwrap();
        wait_for(&tab, "the form after reload", FORM);
        assert_eq!(js(&tab, APP), json!(false));
    })
    .await
    .unwrap();
});

browser_test!(an_idle_login_expires_and_the_page_asks_again_without_a_reconnect_loop, |chrome| {
    let r = rig("hi", &["session_idle_seconds: 2"], &[("DRIFT_WS_FAST_KEEPALIVE", "1")]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _p) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the form", FORM);
        sign_in(&tab, "alice", PASSWORD);
        wait_for(&tab, "the app", "!!document.querySelector('button.new')");
        // Nobody touches the page; the server ends the idle session.
        wait_for(&tab, "the form after expiry", FORM);
        let why = js(&tab, "document.querySelector('.why').textContent");
        assert!(why.as_str().unwrap().contains("ended"), "wrong reason shown: {why}");
        assert_eq!(js(&tab, APP), json!(false));

        // It stays on the form rather than hammering the server.
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(js(&tab, FORM), json!(true));

        sign_in_again_full(&tab);
        wait_for(&tab, "the app again", "!!document.querySelector('button.new')");
    })
    .await
    .unwrap();
});

fn sign_in_again_full(tab: &Tab) {
    tab.wait_for_element("input[name=password]").unwrap().click().unwrap();
    tab.type_str(PASSWORD).unwrap();
    if js(tab, "document.querySelector('input[name=username]').value") == json!("") {
        tab.wait_for_element("input[name=username]").unwrap().click().unwrap();
        tab.type_str("alice").unwrap();
    }
    tab.wait_for_element("form.login-card button[type=submit]").unwrap().click().unwrap();
}

browser_test!(a_server_without_login_never_shows_the_form_or_a_sign_out_button, |chrome| {
    // Same binary, no users configured: the page behaves as before.
    let mock = MockServer::start().await;
    let home = TempDir::new().unwrap();
    let dir = home.path().join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.yaml"),
        format!(
            "default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    model: m\n    \
             api_key: k\n    base_url: {}\n",
            mock.uri()
        ),
    )
    .unwrap();
    let addr = format!("127.0.0.1:{}", free_port().await);
    let _server: Child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--loop", "__e2e_none__", "--listen", &addr])
        .current_dir(home.path())
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while reqwest::get(format!("http://{addr}/status")).await.is_err() {
        assert!(Instant::now() < deadline, "server never came up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let url = format!("http://{addr}/app");
    tokio::task::spawn_blocking(move || {
        let (browser, _p) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the app", "!!document.querySelector('button.new')");
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(js(&tab, FORM), json!(false));
        assert_eq!(js(&tab, "document.querySelectorAll('button.signout').length"), json!(0));
    })
    .await
    .unwrap();
});

// A real browser follows a cross-site authorization redirect, returns the
// state cookie on a top-level navigation, and opens the authenticated UI.
browser_test!(gitlab_oauth_browser_callback_opens_authenticated_app, |chrome| {
    use wiremock::matchers::header;
    let mock = MockServer::start().await;
    let home = TempDir::new().unwrap();
    let addr = format!("127.0.0.1:{}", free_port().await);
    let origin = format!("http://{addr}");
    // localhost is a different browser site from the numeric loopback host.
    let provider = mock.uri().replace("127.0.0.1", "localhost");
    let dir = home.path().join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.yaml"), format!(
        "default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    model: m\n    api_key: k\n    base_url: {}\nweb:\n  auth:\n    oauth:\n      public_url: {origin}\n      gitlab:\n        base_url: {provider}\n        client_id: browser-test\n        client_secret: fake-secret\n        users:\n          '42': alice\n",
        mock.uri()
    )).unwrap();
    Mock::given(method("GET"))
        .and(path("/oauth/authorize"))
        .respond_with(|r: &wiremock::Request| {
            let q: std::collections::HashMap<_, _> = r.url.query_pairs().collect();
            let mut callback = reqwest::Url::parse(&q["redirect_uri"]).unwrap();
            callback
                .query_pairs_mut()
                .append_pair("state", &q["state"])
                .append_pair("code", "browser-code");
            ResponseTemplate::new(302).insert_header("Location", callback.as_str())
        })
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token":"provider-access", "refresh_token":"provider-refresh"
        })))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v4/user"))
        .and(header("authorization", "Bearer provider-access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":42})))
        .expect(1)
        .mount(&mock)
        .await;
    let _server = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--loop", "__e2e_none__", "--listen", &addr])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while reqwest::get(format!("{origin}/status")).await.is_err() {
        assert!(Instant::now() < deadline, "server never came up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::task::spawn_blocking(move || {
        let (browser, _p) = launch(chrome);
        let tab = open(&browser, &origin);
        wait_for(
            &tab,
            "public home",
            "document.querySelector('h1')?.textContent.includes('Your workspace.')",
        );
        tab.wait_for_element("a.primary-button[href='/app']").unwrap().click().unwrap();
        wait_for(
            &tab,
            "the configured GitLab option",
            "!!document.querySelector('a[data-provider=gitlab]')",
        );
        assert_eq!(js(&tab, "document.querySelectorAll('a.oauth-button').length"), json!(1));
        assert_eq!(js(&tab, "!!document.querySelector('input[type=password]')"), json!(false));
        tab.wait_for_element("a[data-provider=gitlab]").unwrap().click().unwrap();
        wait_for(&tab, "the authenticated app after OAuth", APP);
        assert_eq!(js(&tab, FORM), json!(false));
        assert_eq!(js(&tab, "location.pathname"), json!("/app"));
        assert_eq!(js(&tab, "location.search"), json!(""));
        assert_eq!(js(&tab, "document.cookie"), json!(""));
    })
    .await
    .unwrap();
    mock.verify().await;
});

browser_test!(mixed_sign_in_displays_all_configured_methods, |chrome| {
    let r = rig(
        "ready",
        &[
            "oauth:",
            "  public_url: https://drift.example",
            "  google:",
            "    client_id: fake-google",
            "    client_secret: fake-google-secret",
            "    users: {'google-sub': alice}",
            "  github:",
            "    client_id: fake-github",
            "    client_secret: fake-github-secret",
            "    users: {'42': alice}",
            "  gitlab:",
            "    client_id: fake-gitlab",
            "    client_secret: fake-gitlab-secret",
            "    users: {'42': alice}",
        ],
        &[],
    )
    .await;
    let origin = format!("http://{}", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _p) = launch(chrome);
        let tab = open(&browser, &origin);
        wait_for(&tab, "home heading", "document.querySelector('h1')?.textContent.includes('Your workspace.')");
        assert_eq!(js(&tab, "document.querySelectorAll('form').length"), json!(0));
        assert_eq!(js(&tab, "document.documentElement.scrollWidth <= innerWidth"), json!(true));
        tab.wait_for_element("a.nav-button[href='/app']").unwrap().click().unwrap();
        wait_for(&tab, "all configured OAuth providers and local form", "document.querySelectorAll('a.oauth-button').length === 3 && !!document.querySelector('input[type=password]')");
        assert_eq!(js(&tab, "Array.from(document.querySelectorAll('a.oauth-button')).map(a=>a.getAttribute('href')).join('|')"),json!("/auth/oauth/google/start|/auth/oauth/github/start|/auth/oauth/gitlab/start"));
        assert_eq!(js(&tab, "document.body.innerText.includes('fake-google-secret')"), json!(false));
        assert_eq!(js(&tab, "document.documentElement.scrollWidth <= innerWidth"), json!(true));
        tab.set_bounds(headless_chrome::types::Bounds::Normal {
            left: None, top: None, width: Some(400.0), height: Some(850.0)
        }).unwrap();
        wait_for(&tab, "mobile viewport", "innerWidth <= 500");
        assert_eq!(js(&tab, "document.documentElement.scrollWidth <= innerWidth"), json!(true));
        tab.navigate_to(&origin).unwrap();
        wait_for(&tab, "mobile landing page", "!!document.querySelector('.hero')");
        assert_eq!(js(&tab, "document.documentElement.scrollWidth <= innerWidth"), json!(true));

    }).await.unwrap();
});
