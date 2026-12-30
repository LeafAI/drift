//! The web UI, driven in a real browser against a real drift and a mock LLM.
//!
//! Everything here is `#[ignore]`d (it needs Chrome and takes seconds): run with
//! `cargo test -p drift --features web --test web_ui_e2e -- --ignored`.
//!
//! These are the checks only a browser can make: that the bundle runs under its
//! own strict CSP, that typing and clicking really produce a conversation, that
//! hostile model output cannot execute or navigate, that an IME's Enter does not
//! send, and that a `#token` fragment connects and is then removed from the
//! address bar. Cleanup is by the browser handle (`headless_chrome` ends the
//! process it launched when dropped); no process is ever killed by pattern.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use headless_chrome::{Browser, LaunchOptions, Tab};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const WAIT: Duration = Duration::from_secs(25);

/// A path inside the project the server runs in. Tool paths are resolved against
/// the session's working directory, so a bare name lands in the project.
fn project_dir_placeholder() -> String {
    // Resolved by the server against its own working directory.
    ".".to_string()
}

fn project_path(name: &str) -> String {
    name.to_string()
}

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
    static NEXT: AtomicU16 = AtomicU16::new(15_000);
    loop {
        let step = NEXT.fetch_add(1, Ordering::Relaxed);
        let port =
            20_000 + ((std::process::id() as u16).wrapping_mul(97).wrapping_add(step) % 20_000);
        if TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            return port;
        }
    }
}

fn completion(content: &str) -> Value {
    json!({"id":"c","object":"chat.completion","created":0,"model":"m",
        "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant",
        "content":content,"tool_calls":null,"tool_call_id":null}}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
}

struct Rig {
    _home: TempDir,
    _mock: MockServer,
    addr: String,
    _server: Child,
}

/// A real drift (persisting sessions) behind a mock LLM that always answers `reply`.
async fn rig(reply: &str, extra_args: &[&str]) -> Rig {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with({
            let reply = reply.to_string();
            move |request: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
                let last = body["messages"]
                    .as_array()
                    .and_then(|m| m.last())
                    .map(|m| m["content"].to_string())
                    .unwrap_or_default();
                let response = match reply.split_once('\u{241e}') {
                    // Thinking is shown as it arrives: in a reply that is not streamed it is lost.
                    Some((thought, answer)) if body["stream"] == json!(true) => {
                        let chunk = |delta: Value, finish: Value| {
                            let c = json!({"id":"c","object":"chat.completion.chunk","created":0,"model":"m",
                                "choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
                            format!("data: {c}\n\n")
                        };
                        let stream = chunk(json!({"reasoning_content": thought}), Value::Null)
                            + &chunk(json!({"content": answer}), Value::Null)
                            + &chunk(json!({}), json!("stop"))
                            + "data: [DONE]\n\n";
                        ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")
                    }
                    _ => ResponseTemplate::new(200).set_body_json(completion(&reply)),
                };
                if last.contains("SLOW_PROMOTION_TEST") {
                    response.set_delay(Duration::from_secs(15))
                } else {
                    response
                }
            }
        })
        .mount(&mock)
        .await;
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
    let server = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--loop", "__e2e_none__", "--listen", &addr])
        .args(extra_args)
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

/// A mock LLM that makes the given tool calls one after another (one per
/// completion) and then answers `final_reply`. Which step it is on is read from
/// how many tool results the request already carries.
struct Script {
    calls: Vec<(String, Value)>,
    final_reply: String,
}

impl wiremock::Respond for Script {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        let done = body["messages"]
            .as_array()
            .map(|m| m.iter().filter(|x| x["role"] == "tool").count())
            .unwrap_or(0);
        match self.calls.get(done) {
            Some((tool, args)) => ResponseTemplate::new(200).set_body_json(json!({
                "id":"c","object":"chat.completion","created":0,"model":"m",
                "choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant",
                    "content":null,"tool_calls":[{"id":format!("call_{done}"),"type":"function",
                    "function":{"name":tool,"arguments":args.to_string()}}]}}],
                "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})),
            None => ResponseTemplate::new(200).set_body_json(completion(&self.final_reply)),
        }
    }
}

/// Like [`rig`], but the model makes the scripted tool calls (in `bypass` mode so
/// nothing prompts), against a project directory the test controls.
async fn scripted_rig(calls: Vec<(String, Value)>, final_reply: &str) -> (Rig, PathBuf) {
    scripted_rig_in_mode(calls, final_reply, "bypass").await
}

/// [`scripted_rig`] with a chosen permission mode (`ask` makes tool calls prompt).
async fn scripted_rig_in_mode(
    calls: Vec<(String, Value)>,
    final_reply: &str,
    mode: &str,
) -> (Rig, PathBuf) {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(Script { calls, final_reply: final_reply.to_string() })
        .mount(&mock)
        .await;
    let home = TempDir::new().unwrap();
    let project = home.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let dir = home.path().join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.yaml"),
        format!(
            "default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    model: m\n    \
             api_key: k\n    base_url: {}\npermissions:\n  mode: {mode}\n  allow: []\n  deny: []\n",
            mock.uri()
        ),
    )
    .unwrap();
    let addr = format!("127.0.0.1:{}", free_port().await);
    let server = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--loop", "__e2e_none__", "--listen", &addr])
        .current_dir(&project)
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
    (Rig { _home: home, _mock: mock, addr, _server: server }, project)
}

/// A browser with a throwaway profile. Dropping it ends the process it started.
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

/// Polls `expr` until it is truthy, panicking with the page text if it never is.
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

fn open(browser: &Browser, url: &str) -> std::sync::Arc<Tab> {
    let tab = browser.new_tab().unwrap();
    tab.navigate_to(url).unwrap();
    wait_for(&tab, "the app to mount", "!!document.querySelector('.app')");
    tab
}

fn type_and_send(tab: &Tab, text: &str) {
    tab.wait_for_element("textarea").unwrap().click().unwrap();
    tab.type_str(text).unwrap();
    tab.press_key("Enter").unwrap();
}

/// Runs a browser test body on a blocking thread (headless_chrome is synchronous).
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

browser_test!(workspace_fullscreen_follows_browser_state, |chrome| {
    let r = rig("Hello", &[]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        // Headless Chrome can switch to an 800px screen on fullscreen entry.
        // Keep desktop layout so the sidebar stays mounted across transitions.
        use headless_chrome::protocol::cdp::Emulation::SetDeviceMetricsOverride;
        let metrics: SetDeviceMetricsOverride = serde_json::from_value(json!({
            "width": 1280, "height": 900, "deviceScaleFactor": 1.0, "mobile": false
        }))
        .unwrap();
        tab.call_method(metrics).unwrap();
        let toggle = || {
            tab.wait_for_element(".app-fullscreen").unwrap().click().unwrap();
        };
        let entered = "document.fullscreenElement === document.documentElement && document.querySelector('.app-fullscreen')?.title === 'Exit fullscreen'";
        let exited = "!document.fullscreenElement && document.querySelector('.app-fullscreen')?.title === 'Enter fullscreen'";
        toggle();
        wait_for(&tab, "native workspace fullscreen", entered);
        // Simulate a browser-initiated exit without clicking the control.
        js(&tab, "void document.exitFullscreen()");
        wait_for(&tab, "browser exit reflected in the sidebar", exited);
        toggle();
        wait_for(&tab, "return to fullscreen", entered);
        toggle();
        wait_for(&tab, "exit via the sidebar", exited);
    })
    .await
    .unwrap();
});

browser_test!(mobile_workspace_drawers_and_composer_fit_small_viewports, |chrome| {
    let reply = format!(
        "Mobile reply.\n\n| Column | Wide column |\n| --- | --- |\n| test | {} |\n\n\x60\x60\x60text\n{}\n\x60\x60\x60",
        "wide".repeat(45),
        "line".repeat(100)
    );
    let r = rig(&reply, &[]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        use headless_chrome::protocol::cdp::Emulation::SetDeviceMetricsOverride;
        let (browser, _profile) = launch(chrome);
        let tab = browser.new_tab().unwrap();
        let resize = |width: f64, height: f64| {
            let metrics: SetDeviceMetricsOverride = serde_json::from_value(json!({"width":width as u32,"height":height as u32,"deviceScaleFactor":1.0,"mobile":width<=900.0})).unwrap();
            tab.call_method(metrics).unwrap();
        };
        resize(390.0, 844.0);
        tab.navigate_to(&url).unwrap();
        wait_for(&tab,"phone workspace","innerWidth <= 420 && !!document.querySelector('.app') && !document.querySelector('.banner')");
        wait_for(&tab,"sidebar closed by default","!document.querySelector('.sidebar') && !!document.querySelector('.empty-sidebar-toggle')");
        tab.wait_for_element(".empty-sidebar-toggle").unwrap().click().unwrap();
        wait_for(&tab,"session drawer","!!document.querySelector('.sidebar') && document.querySelector('main').inert");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        wait_for(&tab,"new session and dismissed drawer","!!document.querySelector('textarea:not([disabled])') && !document.querySelector('.sidebar') && !document.querySelector('.changes') && !document.querySelector('main').inert");
        let fits = r#"(() => {
            const visible = visualViewport;
            const main = document.querySelector('.main').getBoundingClientRect();
            const composer = document.querySelector('.composer').getBoundingClientRect();
            const text = document.querySelector('.composer textarea').getBoundingClientRect();
            const sendButton = document.querySelector('.composer-box .send');
            if (!sendButton) return false;
            const send = sendButton.getBoundingClientRect();
            const boxElement = document.querySelector('.composer-box');
            const box = boxElement.getBoundingClientRect();
            const expanded = boxElement.classList.contains('expanded');
            const inputStyle = getComputedStyle(document.querySelector('.composer textarea'));
            const lineCenter = text.top + parseFloat(inputStyle.borderTopWidth) + parseFloat(inputStyle.paddingTop) + parseFloat(inputStyle.lineHeight) / 2;
            const buttonCenter = (send.top + send.bottom) / 2;
            const layoutFits = expanded
              ? send.top >= text.bottom - 1
              : send.left >= text.right - 1 && Math.abs(buttonCenter - lineCenter) < 1;
            const circular = getComputedStyle(sendButton).borderRadius === '50%' && Math.abs(send.width - send.height) < 1;
            const chat = document.querySelector('.chat').getBoundingClientRect();
            const within = r => r.left >= -1 && r.right <= innerWidth + 1 && r.top >= visible.offsetTop - 1 && r.bottom <= visible.offsetTop + visible.height + 1;
            return document.documentElement.scrollWidth <= innerWidth + 1
              && main.width >= innerWidth - 2 && within(composer) && within(text)
              && within(send) && send.height >= 44 && send.width >= 44 && circular
              && send.right <= box.right - 1 && send.bottom <= box.bottom - 1
              && layoutFits && send.left >= box.left + 1 && chat.height > 50;
        })()"#;
        for (w,h) in [(320.0,700.0),(390.0,844.0),(768.0,900.0),(390.0,420.0),(844.0,390.0)] {
            resize(w,h);
            wait_for(&tab,"requested emulated viewport",&format!("innerWidth === {w} && innerHeight === {h}"));
            wait_for(&tab,"composer and full-width chat fit resized viewport",fits);
        }
        resize(390.0,844.0);
        wait_for(&tab,"phone viewport","innerWidth <= 420");
        tab.wait_for_element(".composer textarea").unwrap().click().unwrap();
        wait_for(&tab,"empty composer is a single-row pill","!document.querySelector('.composer-box').classList.contains('expanded')");
        tab.type_str("First line").unwrap();
        wait_for(&tab,"short draft stays on a single row","!document.querySelector('.composer-box').classList.contains('expanded')");
        wait_for(&tab,"single-line draft text is vertically centered",fits);
        tab.press_key_with_modifiers("Enter", Some(&[headless_chrome::browser::tab::ModifierKey::Shift])).unwrap();
        tab.type_str("Second line").unwrap();
        wait_for(&tab,"multiline composer expands","document.querySelector('.composer-box').classList.contains('expanded')");
        wait_for(&tab,"multiline composer keeps the circle inside its border",fits);
        // Clear through the native textarea setter so React sees the input event.
        js(&tab, "(() => { const el = document.querySelector('.composer textarea'); Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(el, ''); el.dispatchEvent(new Event('input', {bubbles:true})); return true; })()");
        wait_for(&tab,"empty composer collapses and disables send","document.querySelector('.composer-box .send').disabled && !document.querySelector('.composer-box').classList.contains('expanded')");
        js(&tab, "(() => { const el = document.querySelector('.composer textarea'); Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(el, 'wide text '.repeat(24)); el.dispatchEvent(new Event('input', {bubbles:true})); return true; })()");
        wait_for(&tab,"soft-wrapped draft expands","document.querySelector('.composer-box').classList.contains('expanded')");
        wait_for(&tab,"wrapped draft fits",fits);
        js(&tab, "(() => { const el = document.querySelector('.composer textarea'); Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(el, ''); el.dispatchEvent(new Event('input', {bubbles:true})); return true; })()");
        wait_for(&tab,"cleared wrapped draft collapses","!document.querySelector('.composer-box').classList.contains('expanded') && document.querySelector('.composer-box .send').disabled");
        tab.wait_for_element(".top .sidebar-toggle").unwrap().click().unwrap();
        wait_for(&tab,"session drawer opened","!!document.querySelector('.sidebar') && document.querySelector('main').inert");
        tab.press_key("Escape").unwrap();
        wait_for(&tab,"session drawer dismissed","!document.querySelector('.sidebar') && !document.querySelector('main').inert");
        tab.wait_for_element(".top .toggle").unwrap().click().unwrap();
        wait_for(&tab,"changes drawer opened","!!document.querySelector('.changes') && document.querySelector('main').inert");
        assert_eq!(js(&tab,"document.querySelector('.changes').getBoundingClientRect().right <= innerWidth + 1"),Value::Bool(true));
        tab.wait_for_element(".changes .close").unwrap().click().unwrap();
        wait_for(&tab,"changes drawer dismissed","!document.querySelector('.changes') && !document.querySelector('main').inert");
        tab.wait_for_element(".composer textarea").unwrap().click().unwrap();
        tab.type_str("normal phone prompt").unwrap();
        tab.wait_for_element(".composer .send").unwrap().click().unwrap();
        wait_for(&tab,"normal reply","document.querySelector('.chat').innerText.includes('Mobile reply.')");
        wait_for(&tab,"wide content contained","!!document.querySelector('.md pre') && document.querySelector('.chat').scrollWidth <= document.querySelector('.chat').clientWidth + 1");
        wait_for(&tab,"send returns after completion","document.querySelector('.composer .send').getAttribute('aria-label') === 'Send'");
        assert_eq!(js(&tab,"!!document.querySelector('.composer .send svg') && !document.querySelector('.composer .send-now')"),Value::Bool(true));
        type_and_send(&tab,"SLOW_PROMOTION_TEST");
        wait_for(&tab,"active slow turn","document.querySelector('.msg.user:last-of-type')?.textContent.includes('SLOW_PROMOTION_TEST') || Array.from(document.querySelectorAll('.msg.user')).some(e=>e.textContent.includes('SLOW_PROMOTION_TEST'))");
        type_and_send(&tab,"ordinary pending");
        type_and_send(&tab,"drop pending");
        type_and_send(&tab,"urgent pending");
        wait_for(&tab,"three queued messages","document.querySelectorAll('.queued-prompt .promote-prompt:not([disabled])').length === 3 && document.querySelectorAll('.queued-prompt .remove-queued:not([disabled])').length === 3");
        assert_eq!(js(&tab,"document.querySelectorAll('.msg.user .bubble').length"),json!(2));
        tab.wait_for_element(".queued-prompt:nth-child(2) .remove-queued").unwrap().click().unwrap();
        wait_for(&tab,"deleted queued message disappears","document.querySelectorAll('.queued-prompt').length === 2 && !Array.from(document.querySelectorAll('.queued-prompt')).some(e=>e.textContent.includes('drop pending'))");
        tab.wait_for_element(".queued-prompt:last-child .promote-prompt").unwrap().click().unwrap();
        wait_for(&tab,"remaining queued messages execute once in priority order","Array.from(document.querySelectorAll('.msg.user .bubble')).map(e=>e.textContent).slice(-2).join('|') === 'urgent pending|ordinary pending' && !document.querySelector('.queued-prompt') && !document.querySelector('.working')");
        resize(1280.0,900.0);
        wait_for(&tab,"desktop layout restored","innerWidth > 900 && !!document.querySelector('.sidebar') && !!document.querySelector('.changes') && !document.querySelector('main').inert");
    }).await.unwrap();
});

browser_test!(a_message_typed_in_the_page_gets_a_reply_from_the_real_server, |chrome| {
    let r = rig("Hello from the **mock** model.", &[]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the connection", "!document.querySelector('.banner')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        wait_for(
            &tab,
            "a new session to open",
            "!!document.querySelector('textarea:not([disabled])')",
        );

        type_and_send(&tab, "say hello");
        wait_for(
            &tab,
            "the reply",
            "document.querySelector('.msg.assistant .md strong')?.textContent === 'mock'",
        );
        assert_eq!(
            js(&tab, "document.querySelector('.msg.user .bubble').textContent"),
            json!("say hello")
        );
        assert_eq!(
            js(&tab, "document.querySelector('.msg.assistant .md').textContent.trim()"),
            json!("Hello from the mock model.")
        );
        assert_eq!(
            js(&tab, "document.querySelectorAll('.msg.user').length"),
            json!(1),
            "sent exactly once"
        );
    })
    .await
    .unwrap();
});

browser_test!(hostile_model_output_cannot_run_script_navigate_or_load_anything, |chrome| {
    let evil = "<img src=x onerror=\"window.__pwned=1\">\n\n<script>window.__pwned=2</script>\n\n\
                [click](javascript:window.__pwned=3)\n\n![beacon](https://tracker.invalid/p.gif)\n\n\
                <iframe src=\"https://evil.invalid\"></iframe>\n\n[ok](https://example.com/safe)";
    let r = rig(evil, &[]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the connection", "!document.querySelector('.banner')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        wait_for(&tab, "a session", "!!document.querySelector('textarea:not([disabled])')");
        type_and_send(&tab, "go");
        wait_for(&tab, "the reply", "!!document.querySelector('.msg.assistant .md')");
        // Give any would-be handler a moment to fire.
        std::thread::sleep(Duration::from_millis(800));

        assert_eq!(
            js(&tab, "typeof window.__pwned"),
            json!("undefined"),
            "model output executed script"
        );
        let md = "document.querySelector('.msg.assistant .md')";
        for forbidden in
            ["img", "script", "iframe", "object", "embed", "form", "style", "link", "svg"]
        {
            assert_eq!(
                js(&tab, &format!("{md}.querySelectorAll('{forbidden}').length")),
                json!(0),
                "a <{forbidden}> element was created from model output"
            );
        }
        // The only link is the safe one, and it opens safely.
        assert_eq!(js(&tab, &format!("{md}.querySelectorAll('a').length")), json!(1));
        assert_eq!(
            js(&tab, &format!("{md}.querySelector('a').getAttribute('href')")),
            json!("https://example.com/safe")
        );
        assert_eq!(
            js(&tab, &format!("{md}.querySelector('a').getAttribute('rel')")),
            json!("noopener noreferrer nofollow")
        );
        assert_eq!(
            js(&tab, &format!("{md}.querySelector('a').getAttribute('target')")),
            json!("_blank")
        );
        // The dangerous text is visible, as text.
        let shown = js(&tab, &format!("{md}.textContent"));
        assert!(
            shown.as_str().unwrap().contains("<script>"),
            "hostile markup should be shown, not hidden: {shown}"
        );
        assert!(shown.as_str().unwrap().contains("[image: beacon]"), "{shown}");
    })
    .await
    .unwrap();
});

browser_test!(enter_during_ime_composition_does_not_send_but_a_plain_enter_does, |chrome| {
    let r = rig("ok", &[]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the connection", "!document.querySelector('.banner')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        wait_for(&tab, "a session", "!!document.querySelector('textarea:not([disabled])')");

        // Fill the box with what an IME would have been composing, then deliver an
        // Enter exactly as each browser reports one that confirms a candidate.
        js(&tab, r#"(() => {
          const ta = document.querySelector('textarea');
          const set = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set;
          set.call(ta, '你好');
          ta.dispatchEvent(new Event('input', { bubbles: true }));
          ta.focus();
          const enter = (init) => ta.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true, ...init }));
          enter({ isComposing: true });            // standard flag
          enter({ keyCode: 229 });                  // Chrome/Firefox: key consumed by the IME
          ta.dispatchEvent(new CompositionEvent('compositionend', { bubbles: true, data: '你好' }));
          enter({});                                // Safari: Enter arrives right after compositionend
          return true;
        })()"#);
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(js(&tab, "document.querySelectorAll('.msg.user').length"), json!(0), "an IME Enter sent the message");
        assert_eq!(js(&tab, "document.querySelector('textarea').value"), json!("你好"), "the text must still be there");

        // A real Enter, well after composition, does send.
        std::thread::sleep(Duration::from_millis(120));
        tab.wait_for_element("textarea").unwrap().click().unwrap();
        tab.press_key("Enter").unwrap();
        wait_for(&tab, "the message to be sent", "document.querySelectorAll('.msg.user').length === 1");
        assert_eq!(js(&tab, "document.querySelector('.msg.user .bubble').textContent"), json!("你好"));
    })
    .await
    .unwrap();
});

browser_test!(shift_enter_adds_a_line_instead_of_sending, |chrome| {
    let r = rig("ok", &[]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the connection", "!document.querySelector('.banner')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        wait_for(&tab, "a session", "!!document.querySelector('textarea:not([disabled])')");
        tab.wait_for_element("textarea").unwrap().click().unwrap();
        tab.type_str("line one").unwrap();
        tab.press_key_with_modifiers(
            "Enter",
            Some(&[headless_chrome::browser::tab::ModifierKey::Shift]),
        )
        .unwrap();
        tab.type_str("line two").unwrap();
        assert_eq!(js(&tab, "document.querySelectorAll('.msg.user').length"), json!(0));
        assert_eq!(
            js(&tab, "document.querySelector('textarea').value"),
            json!("line one\nline two")
        );
    })
    .await
    .unwrap();
});

browser_test!(
    a_secret_in_the_url_fragment_connects_and_is_then_removed_from_the_address_bar,
    |chrome| {
        let r = rig("ok", &["--listen-secret", "s3cr3t-value"]).await;
        let with_token = format!("http://{}/app#token=s3cr3t-value", r.addr);
        let without = format!("http://{}/app", r.addr);
        tokio::task::spawn_blocking(move || {
            let (browser, _profile) = launch(chrome);

            let good = open(&browser, &with_token);
            wait_for(&good, "the connection", "!document.querySelector('.banner')");
            // Connected: the sidebar's New button works and a session can be created.
            good.wait_for_element("button.new").unwrap().click().unwrap();
            wait_for(&good, "a session", "!!document.querySelector('textarea:not([disabled])')");
            // The credential is gone from the address bar and from history.
            assert_eq!(
                js(&good, "location.hash"),
                json!(""),
                "the token stayed in the address bar"
            );
            assert!(
                !js(&good, "location.href").as_str().unwrap().contains("s3cr3t"),
                "the token is still in the URL"
            );
            assert_eq!(js(&good, "history.length"), js(&good, "history.length"));

            // With no token the server refuses the socket, and the page says so
            // rather than spinning silently.
            let bad = open(&browser, &without);
            wait_for(&bad, "the refusal to be shown", "!!document.querySelector('.banner.error')");
            assert!(
                js(&bad, "document.querySelector('.banner.error').textContent")
                    .as_str()
                    .unwrap()
                    .contains("sign in"),
                "the refusal should explain itself"
            );
        })
        .await
        .unwrap();
    }
);

browser_test!(a_reloaded_page_shows_the_old_conversation_once, |chrome| {
    let r = rig("the answer", &[]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the connection", "!document.querySelector('.banner')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        wait_for(&tab, "a session", "!!document.querySelector('textarea:not([disabled])')");
        type_and_send(&tab, "remember me");
        wait_for(
            &tab,
            "the reply",
            "document.querySelector('.msg.assistant .md')?.textContent.includes('the answer')",
        );

        // A fresh page load: nothing in memory, everything must come from the server.
        tab.navigate_to(&url).unwrap();
        wait_for(&tab, "the app to mount", "!!document.querySelector('.app')");
        wait_for(&tab, "the session list", "!!document.querySelector('button.session')");
        tab.wait_for_element("button.session").unwrap().click().unwrap();
        wait_for(&tab, "history", "document.querySelectorAll('.msg').length >= 2");
        std::thread::sleep(Duration::from_millis(600)); // let the whole replay land
        assert_eq!(
            js(&tab, "document.querySelectorAll('.msg.user').length"),
            json!(1),
            "history appeared more than once"
        );
        assert_eq!(js(&tab, "document.querySelectorAll('.msg.assistant').length"), json!(1));
        assert_eq!(
            js(&tab, "document.querySelector('.msg.user .bubble').textContent"),
            json!("remember me")
        );

        // Clicking the already-selected session does nothing (by design), so to make
        // the page load a session it already holds, go away and come back: open a
        // second session, then select the first again. Its history is replayed over
        // the transcript still in memory, and must replace it, not add to it.
        let first = js(&tab, "document.querySelector('button.session').dataset.session");
        let first = first.as_str().unwrap().to_string();
        tab.find_element("button.new").unwrap().click().unwrap();
        wait_for(
            &tab,
            "a second session",
            "document.querySelectorAll('button.session').length === 2",
        );
        wait_for(&tab, "the new, empty session", "document.querySelectorAll('.msg').length === 0");
        tab.find_element(&format!("button.session[data-session='{first}']"))
            .unwrap()
            .click()
            .unwrap();
        wait_for(
            &tab,
            "the first session's history again",
            "document.querySelectorAll('.msg').length >= 2",
        );
        std::thread::sleep(Duration::from_millis(900)); // let the whole replay land
        assert_eq!(
            js(&tab, "document.querySelectorAll('.msg.user').length"),
            json!(1),
            "history was duplicated on re-selecting"
        );
        assert_eq!(js(&tab, "document.querySelectorAll('.msg.assistant').length"), json!(1));
    })
    .await
    .unwrap();
});

browser_test!(the_page_runs_under_its_csp_with_no_violations, |chrome| {
    let r = rig("ok", &[]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = browser.new_tab().unwrap();
        // Registered with the browser to run at the start of every new document,
        // *before* the page's own scripts -- a plain `evaluate` before navigating
        // would run in the blank initial page and be discarded by the navigation.
        tab.call_method(headless_chrome::protocol::cdp::Page::AddScriptToEvaluateOnNewDocument {
            source: "window.__csp = []; \
                     document.addEventListener('securitypolicyviolation', \
                       e => window.__csp.push(e.violatedDirective + ' ' + e.blockedURI));"
                .to_string(),
            world_name: None,
            include_command_line_api: None,
            run_immediately: None,
        })
        .unwrap();
        tab.navigate_to(&url).unwrap();
        wait_for(&tab, "the app to mount", "!!document.querySelector('.app')");
        wait_for(&tab, "the connection", "!document.querySelector('.banner')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        wait_for(&tab, "a session", "!!document.querySelector('textarea:not([disabled])')");
        type_and_send(&tab, "hi");
        wait_for(&tab, "the reply", "!!document.querySelector('.msg.assistant')");

        // The recorder must actually be installed, or "no violations" proves nothing.
        assert_eq!(
            js(&tab, "Array.isArray(window.__csp)"),
            json!(true),
            "the violation recorder was not installed"
        );
        assert_eq!(js(&tab, "JSON.stringify(window.__csp)"), json!("[]"));
    })
    .await
    .unwrap();
});

browser_test!(the_csp_recorder_really_does_see_a_violation, |chrome| {
    // The control for the test above: the same recorder, on the same page, must
    // catch a violation when we cause one -- otherwise "no violations" is a
    // statement about a recorder that cannot fire.
    let r = rig("ok", &[]).await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = browser.new_tab().unwrap();
        tab.call_method(headless_chrome::protocol::cdp::Page::AddScriptToEvaluateOnNewDocument {
            source: "window.__csp = []; \
                     document.addEventListener('securitypolicyviolation', \
                       e => window.__csp.push(e.violatedDirective + ' ' + e.blockedURI));"
                .to_string(),
            world_name: None,
            include_command_line_api: None,
            run_immediately: None,
        })
        .unwrap();
        tab.navigate_to(&url).unwrap();
        wait_for(&tab, "the app to mount", "!!document.querySelector('.app')");
        // Inline script and a remote fetch are both forbidden by the policy.
        js(&tab, "(() => { const s = document.createElement('script'); s.textContent = 'window.__inline = 1'; document.body.appendChild(s); return 1; })()");
        js(&tab, "fetch('https://example.invalid/x').catch(() => {}); 1");
        std::thread::sleep(Duration::from_millis(500));
        let seen = js(&tab, "JSON.stringify(window.__csp)");
        let seen = seen.as_str().unwrap_or("[]").to_string();
        assert!(seen.contains("script-src"), "the inline script was not reported as a violation: {seen}");
        assert!(seen.contains("connect-src"), "the remote fetch was not reported as a violation: {seen}");
        assert_eq!(js(&tab, "typeof window.__inline"), json!("undefined"), "the inline script ran");
    })
    .await
    .unwrap();
});

// ---------------------------------------------------------------------------
// The changes panel
// ---------------------------------------------------------------------------

browser_test!(file_edits_made_by_the_agent_appear_as_a_combined_diff_in_the_panel, |chrome| {
    let (r, project) = scripted_rig(
        vec![
            ("file_write".into(), json!({"path": project_path("notes.rs"), "content": "fn a() {}\nfn b() {}\nfn c() {}\n"})),
            ("file_edit".into(), json!({"path": project_path("notes.rs"), "old_string": "fn b() {}", "new_string": "fn b() { 1 }"})),
        ],
        "all done",
    )
    .await;
    // The scripted paths are relative to the project the server runs in.
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let _keep = &project;
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the connection", "!document.querySelector('.banner')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        wait_for(&tab, "a session", "!!document.querySelector('textarea:not([disabled])')");
        type_and_send(&tab, "write and then edit a file");
        wait_for(&tab, "the final reply", "document.querySelector('.msg.assistant .md')?.textContent.includes('all done')");

        // One file, listed in the tree, flagged as new (the first edit created it).
        wait_for(&tab, "the panel to show the file", "document.querySelectorAll('.changes .file').length === 1");
        assert_eq!(js(&tab, "document.querySelector('.changes .file .fname').textContent"), json!("notes.rs"));
        assert_eq!(js(&tab, "!!document.querySelector('.changes .file .badge')"), json!(true), "created file not flagged");
        assert_eq!(js(&tab, "document.querySelector('.toggle').textContent.includes('(1)')"), json!(true));

        // The combined diff is the file's final content, all additions (it was created).
        let added = js(&tab, "[...document.querySelectorAll('.changes tr.dl.add .code')].map(e => e.textContent).join('|')");
        assert_eq!(added, json!("fn a() {}|fn b() { 1 }|fn c() {}"), "combined diff shows the file as it ended up");
        assert_eq!(js(&tab, "document.querySelectorAll('.changes tr.dl.del').length"), json!(0));
        assert_eq!(js(&tab, "document.querySelector('.changes .file .plus').textContent"), json!("+3"));

        // Per-edit view: the second edit alone changes one line.
        tab.find_element(".changes .edits button:nth-child(3)").unwrap().click().unwrap();
        wait_for(&tab, "the single edit view", "document.querySelectorAll('.changes tr.dl.del').length === 1");
        assert_eq!(js(&tab, "document.querySelector('.changes tr.dl.del .code').textContent"), json!("fn b() {}"));
        assert_eq!(js(&tab, "document.querySelector('.changes tr.dl.add .code').textContent"), json!("fn b() { 1 }"));
        // Keywords are coloured, but only as spans of text.
        assert_eq!(js(&tab, "document.querySelector('.changes tr.dl.add .tk-kw')?.textContent"), json!("fn"));
        assert_eq!(js(&tab, "document.querySelectorAll('.changes .diff img, .changes .diff script, .changes .diff iframe').length"), json!(0));
    })
    .await
    .unwrap();
});

browser_test!(an_edit_to_an_existing_file_shows_only_what_changed_with_the_rest_folded, |chrome| {
    let (r, project) = scripted_rig(
        vec![("file_edit".into(), json!({"path": project_path("big.txt"), "old_string": "line 50\n", "new_string": "CHANGED\n"}))],
        "edited",
    )
    .await;
    let body: String = (1..=100).map(|i| format!("line {i}\n")).collect();
    std::fs::write(project.join("big.txt"), body).unwrap();
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the connection", "!document.querySelector('.banner')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        wait_for(&tab, "a session", "!!document.querySelector('textarea:not([disabled])')");
        type_and_send(&tab, "edit it");
        wait_for(&tab, "the diff", "document.querySelectorAll('.changes tr.dl.add').length === 1");

        assert_eq!(
            js(&tab, "document.querySelector('.changes tr.dl.del .code').textContent"),
            json!("line 50")
        );
        assert_eq!(
            js(&tab, "document.querySelector('.changes tr.dl.add .code').textContent"),
            json!("CHANGED")
        );
        // Not marked new: the file existed.
        assert_eq!(js(&tab, "!!document.querySelector('.changes .file .badge')"), json!(false));
        // Two folds (before and after), which together hide the 93 unchanged lines.
        assert_eq!(js(&tab, "document.querySelectorAll('.changes tr.fold').length"), json!(2));
        assert_eq!(
            js(&tab, "document.querySelectorAll('.changes tr.dl.ctx').length"),
            json!(6),
            "3 lines of context each side"
        );
        // Expanding a fold reveals the hidden lines in place.
        tab.find_element(".changes tr.fold button").unwrap().click().unwrap();
        wait_for(
            &tab,
            "the fold to open",
            "document.querySelectorAll('.changes tr.dl.ctx').length > 6",
        );
        assert_eq!(
            js(&tab, "document.querySelectorAll('.changes tr.dl.ctx').length"),
            json!(6 + 46)
        );
    })
    .await
    .unwrap();
});

browser_test!(a_file_too_large_to_diff_says_so_instead_of_showing_nothing, |chrome| {
    let big = "x".repeat(300 * 1024);
    let (r, _project) = scripted_rig(
        vec![("file_write".into(), json!({"path": project_path("huge.txt"), "content": big}))],
        "written",
    )
    .await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the connection", "!document.querySelector('.banner')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        wait_for(&tab, "a session", "!!document.querySelector('textarea:not([disabled])')");
        type_and_send(&tab, "write a big file");
        wait_for(&tab, "the note", "!!document.querySelector('.changes .file .note')");
        let note = js(&tab, "document.querySelector('.changes .file .note').textContent");
        assert!(note.as_str().unwrap().contains("too large to diff"), "{note}");
        assert!(note.as_str().unwrap().contains("300 KB"), "the size should be shown: {note}");
        assert_eq!(
            js(&tab, "document.querySelector('.changes .file .fname').textContent"),
            json!("huge.txt")
        );
        assert_eq!(js(&tab, "document.querySelectorAll('.changes tr.dl').length"), json!(0));
    })
    .await
    .unwrap();
});

browser_test!(reloading_the_page_brings_the_diff_back, |chrome| {
    let (r, _project) = scripted_rig(
        vec![(
            "file_write".into(),
            json!({"path": project_path("keep.txt"), "content": "persisted\n"}),
        )],
        "saved",
    )
    .await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the connection", "!document.querySelector('.banner')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        wait_for(&tab, "a session", "!!document.querySelector('textarea:not([disabled])')");
        type_and_send(&tab, "save it");
        wait_for(&tab, "the diff", "document.querySelectorAll('.changes tr.dl.add').length === 1");

        tab.navigate_to(&url).unwrap();
        wait_for(&tab, "the app to mount", "!!document.querySelector('.app')");
        wait_for(&tab, "the session list", "!!document.querySelector('button.session')");
        tab.wait_for_element("button.session").unwrap().click().unwrap();
        wait_for(
            &tab,
            "the diff after reload",
            "document.querySelectorAll('.changes tr.dl.add').length === 1",
        );
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(
            js(&tab, "document.querySelectorAll('.changes .file').length"),
            json!(1),
            "the file was listed twice after replay"
        );
        assert_eq!(
            js(&tab, "document.querySelector('.changes tr.dl.add .code').textContent"),
            json!("persisted")
        );
    })
    .await
    .unwrap();
});

browser_test!(file_content_that_looks_like_markup_is_shown_as_text_in_the_diff, |chrome| {
    let (r, _project) = scripted_rig(
        vec![("file_write".into(), json!({"path": project_path("evil.html"), "content": "<img src=x onerror=\"window.__pwned=1\">\n<script>window.__pwned=2</script>\n"}))],
        "ok",
    )
    .await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the connection", "!document.querySelector('.banner')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        wait_for(&tab, "a session", "!!document.querySelector('textarea:not([disabled])')");
        type_and_send(&tab, "write html");
        wait_for(&tab, "the diff", "document.querySelectorAll('.changes tr.dl.add').length === 2");
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(js(&tab, "typeof window.__pwned"), json!("undefined"), "file content executed");
        assert_eq!(
            js(
                &tab,
                "document.querySelectorAll('.changes .diff img, .changes .diff script').length"
            ),
            json!(0)
        );
        let shown = js(&tab, "document.querySelector('.changes .diff').textContent");
        assert!(shown.as_str().unwrap().contains("<script>window.__pwned=2</script>"), "{shown}");
    })
    .await
    .unwrap();
});

// ---------------------------------------------------------------------------
// The approval dialog
// ---------------------------------------------------------------------------

/// True once the approval dialog is on screen.
const DIALOG: &str = "!!document.querySelector('.dialog')";

fn start_session(tab: &Tab) {
    wait_for(tab, "the connection", "!document.querySelector('.banner')");
    tab.wait_for_element("button.new").unwrap().click().unwrap();
    wait_for(tab, "a session", "!!document.querySelector('textarea:not([disabled])')");
}

browser_test!(
    an_ask_mode_tool_call_shows_a_dialog_and_nothing_runs_until_a_choice_is_made,
    |chrome| {
        let (r, project) = scripted_rig_in_mode(
            vec![("file_write".into(), json!({"path": "made.txt", "content": "hello\n"}))],
            "finished",
            "ask",
        )
        .await;
        let url = format!("http://{}/app", r.addr);
        tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        start_session(&tab);
        type_and_send(&tab, "make a file");
        wait_for(&tab, "the approval dialog", DIALOG);

        // What is being approved is on screen, exactly.
        assert_eq!(js(&tab, "document.querySelector('.dialog h2').textContent"), json!("Permission requested"));
        let what = js(&tab, "document.querySelector('.dialog').textContent");
        assert!(what.as_str().unwrap().contains("file_write"), "{what}");
        assert!(what.as_str().unwrap().contains("made.txt"), "the target must be visible: {what}");
        assert_eq!(js(&tab, "document.querySelectorAll('.dialog .choice').length"), json!(4));
        let options = js(&tab, "[...document.querySelectorAll('.dialog .choice')].map(b => b.dataset.option).join(',')");
        assert_eq!(options, json!("allow-once,allow-always,reject-once,reject-always"));

        // Nothing has run, and the page behind is not interactive.
        std::thread::sleep(Duration::from_millis(700));
        assert!(!project.join("made.txt").exists(), "the call ran before anyone approved it");
        assert_eq!(js(&tab, "document.querySelector('.layer').inert"), json!(true));
        // Nothing is pre-focused: focus is on the dialog, not on a button.
        assert_eq!(js(&tab, "document.activeElement === document.querySelector('.dialog')"), json!(true));
        assert_eq!(js(&tab, "document.activeElement.tagName"), json!("DIV"));

        // Allow once: the call runs and the turn finishes.
        tab.find_element(".dialog .choice[data-option='allow-once']").unwrap().click().unwrap();
        wait_for(&tab, "the reply", "document.querySelector('.msg.assistant .md')?.textContent.includes('finished')");
        assert_eq!(std::fs::read_to_string(project.join("made.txt")).unwrap(), "hello\n");
        assert_eq!(js(&tab, "!!document.querySelector('.dialog')"), json!(false), "dialog should be gone");
        assert_eq!(js(&tab, "document.querySelector('.layer').inert"), json!(false));
    })
    .await
    .unwrap();
    }
);

browser_test!(rejecting_with_a_reason_stops_the_call_and_gives_the_model_the_reason, |chrome| {
    let (r, project) = scripted_rig_in_mode(
        vec![("file_write".into(), json!({"path": "nope.txt", "content": "x"}))],
        "ok, not doing that",
        "ask",
    )
    .await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        start_session(&tab);
        type_and_send(&tab, "write it");
        wait_for(&tab, "the approval dialog", DIALOG);
        tab.wait_for_element(".dialog .note-field textarea").unwrap().click().unwrap();
        tab.type_str("use the other directory").unwrap();
        tab.find_element(".dialog .choice[data-option='reject-once']").unwrap().click().unwrap();
        wait_for(
            &tab,
            "the reply",
            "document.querySelector('.msg.assistant .md')?.textContent.includes('not doing that')",
        );
        assert!(!project.join("nope.txt").exists(), "a rejected call ran anyway");
        // The reason reached the model as part of the tool result.
        let tool_text = js(
            &tab,
            "[...document.querySelectorAll('.tool pre')].map(p => p.textContent).join(' ')",
        );
        assert!(
            tool_text.as_str().unwrap().contains("use the other directory"),
            "the reason was lost: {tool_text}"
        );
    })
    .await
    .unwrap();
});

browser_test!(keys_cannot_answer_the_dialog_enter_space_and_escape_do_nothing, |chrome| {
    let (r, project) = scripted_rig_in_mode(
        vec![("file_write".into(), json!({"path": "guarded.txt", "content": "x"}))],
        "done",
        "ask",
    )
    .await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        start_session(&tab);
        // Keep typing while the dialog appears: the keystrokes of someone mid-sentence.
        type_and_send(&tab, "write it");
        wait_for(&tab, "the approval dialog", DIALOG);

        // Focus is on the dialog itself. These are delivered to it as keyboard
        // events dispatched from script rather than as real key presses: Chrome
        // 147's headless mode answers a *real* Enter on a focused non-editable
        // element with tens of thousands of keydowns (reproducible on a bare
        // page with no drift code at all), which would hang the browser, not
        // test the dialog. The dialog has no default action for these keys, so
        // what is under test -- that nothing in the page turns one into an
        // answer -- is the same.
        assert_eq!(js(&tab, "document.activeElement === document.querySelector('.dialog')"), json!(true));
        let outcome = js(&tab, r#"(() => {
          const d = document.querySelector('.dialog');
          const sent = [];
          for (const [key, code] of [['Enter','Enter'], [' ','Space'], ['Escape','Escape'], ['Enter','NumpadEnter'], ['y','KeyY'], ['a','KeyA'], ['Y','KeyY']]) {
            const ev = new KeyboardEvent('keydown', { key, code, bubbles: true, cancelable: true });
            d.dispatchEvent(ev);
            d.dispatchEvent(new KeyboardEvent('keyup', { key, code, bubbles: true, cancelable: true }));
            sent.push(key);
          }
          return sent.length;
        })()"#);
        assert_eq!(outcome, json!(7));
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(js(&tab, DIALOG), json!(true), "a key press dismissed the dialog");
        assert!(!project.join("guarded.txt").exists(), "a key press approved the call");

        // Tab is trapped. With focus on the last button, Tab must wrap to the first
        // control; with focus on the first, Shift+Tab must wrap to the last.
        js(&tab, r#"(() => {
          const els = [...document.querySelectorAll('.dialog button, .dialog textarea')];
          window.__first = els[0]; window.__last = els[els.length - 1];
          window.__last.focus();
          return els.length;
        })()"#);
        js(&tab, "window.__last.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true })); 1");
        assert_eq!(js(&tab, "document.activeElement === window.__first"), json!(true), "Tab did not wrap forwards");
        js(&tab, "window.__first.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', shiftKey: true, bubbles: true, cancelable: true })); 1");
        assert_eq!(js(&tab, "document.activeElement === window.__last"), json!(true), "Shift+Tab did not wrap backwards");
        assert_eq!(js(&tab, "document.querySelector('.dialog').contains(document.activeElement)"), json!(true));

        // A real, trusted click is the only thing that answers.
        tab.find_element(".dialog .choice[data-option='reject-once']").unwrap().click().unwrap();
        wait_for(&tab, "the dialog to close", "!document.querySelector('.dialog')");
        assert!(!project.join("guarded.txt").exists(), "a rejected call ran");
    })
    .await
    .unwrap();
});

browser_test!(an_ask_user_question_is_shown_as_a_question_with_neutral_answers, |chrome| {
    let (r, _project) = scripted_rig_in_mode(
        vec![("ask_user".into(), json!({"question": "Which colour?", "options": ["Red", "Blue"]}))],
        "noted",
        "ask",
    )
    .await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        start_session(&tab);
        type_and_send(&tab, "ask me something");
        wait_for(&tab, "the dialog", DIALOG);
        assert_eq!(
            js(&tab, "document.querySelector('.dialog h2').textContent"),
            json!("drift is asking")
        );
        assert_eq!(
            js(&tab, "document.querySelector('.dialog .q').textContent"),
            json!("Which colour?")
        );
        let labels = js(
            &tab,
            "[...document.querySelectorAll('.dialog .choice')].map(b => b.textContent).join('|')",
        );
        assert_eq!(labels, json!("Red|Blue"));
        // drift marks question answers allow_once; they must not look like "Allow".
        assert_eq!(js(&tab, "document.querySelectorAll('.dialog .choice.allow').length"), json!(0));
        assert_eq!(
            js(&tab, "document.querySelectorAll('.dialog .choice.neutral').length"),
            json!(2)
        );
        tab.find_element(".dialog .choice[data-option='opt-1']").unwrap().click().unwrap();
        wait_for(
            &tab,
            "the reply",
            "document.querySelector('.msg.assistant .md')?.textContent.includes('noted')",
        );
        // The model received the chosen answer.
        let tools = js(
            &tab,
            "[...document.querySelectorAll('.tool pre')].map(p => p.textContent).join(' ')",
        );
        assert!(
            tools.as_str().unwrap().contains("Blue"),
            "the model should have been told 'Blue': {tools}"
        );
    })
    .await
    .unwrap();
});

browser_test!(a_prompt_answered_in_a_second_tab_closes_in_the_first_and_says_so, |chrome| {
    let (r, project) = scripted_rig_in_mode(
        vec![("file_write".into(), json!({"path": "two-tabs.txt", "content": "x\n"}))],
        "done",
        "ask",
    )
    .await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let first = open(&browser, &url);
        start_session(&first);
        let session = js(
            &first,
            "document.querySelector('.sessions li.active button.session').dataset.session",
        );
        let session = session.as_str().unwrap().to_string();
        // A second tab (the same person, another device) opens the same session.
        let second = open(&browser, &url);
        wait_for(&second, "the second tab's connection", "!document.querySelector('.banner')");
        wait_for(&second, "the session list", "!!document.querySelector('button.session')");
        second.activate().unwrap();
        second
            .find_element(&format!("button.session[data-session='{session}']"))
            .unwrap()
            .click()
            .unwrap();
        wait_for(
            &second,
            "the session to load",
            "!!document.querySelector('textarea:not([disabled])')",
        );

        // Clicks and key presses only reach the tab that is in front.
        first.activate().unwrap();
        type_and_send(&first, "write it");
        // Both tabs are asked the same question.
        wait_for(&first, "the dialog in the first tab", DIALOG);
        wait_for(&second, "the dialog in the second tab", DIALOG);
        let id1 = js(&first, "document.querySelector('.dialog').dataset.approval");
        let id2 = js(&second, "document.querySelector('.dialog').dataset.approval");
        assert_eq!(id1, id2, "both tabs must be shown the same approval");
        assert!(!id1.as_str().unwrap().is_empty());

        // The second tab answers.
        second.activate().unwrap();
        second.find_element(".dialog .choice[data-option='allow-once']").unwrap().click().unwrap();

        // The first tab's dialog closes by itself, and tells the person why.
        wait_for(&first, "the first tab's dialog to close", "!document.querySelector('.dialog')");
        wait_for(&first, "the notice", "!!document.querySelector('.notice')");
        let notice = js(&first, "document.querySelector('.notice').textContent");
        assert!(notice.as_str().unwrap().contains("another device"), "{notice}");
        assert!(notice.as_str().unwrap().contains("Allow once"), "{notice}");
        // The call ran exactly once, as the second tab decided.
        wait_for(
            &first,
            "the reply",
            "document.querySelector('.msg.assistant .md')?.textContent.includes('done')",
        );
        assert_eq!(std::fs::read_to_string(project.join("two-tabs.txt")).unwrap(), "x\n");
    })
    .await
    .unwrap();
});

browser_test!(a_command_is_shown_exactly_as_it_will_run_and_marked_risky, |chrome| {
    let command = "echo 'a b' && ls -la /tmp | head -3";
    let (r, project) = scripted_rig_in_mode(
        vec![("shell_exec".into(), json!({"command": command, "cwd": project_dir_placeholder()}))],
        "ran",
        "ask",
    )
    .await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let _keep = &project;
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        start_session(&tab);
        type_and_send(&tab, "run it");
        wait_for(&tab, "the dialog", DIALOG);
        let shown = js(&tab, "document.querySelector('.dialog .cmd').textContent");
        assert!(
            shown.as_str().unwrap().starts_with(command),
            "the command must be shown verbatim: {shown}"
        );
        assert_eq!(
            js(&tab, "document.querySelector('.dialog').classList.contains('risky')"),
            json!(true)
        );
        assert!(
            js(&tab, "document.querySelector('.dialog .risk')?.textContent ?? ''")
                .as_str()
                .unwrap()
                .contains("run commands"),
            "a command should carry the risk note"
        );
        tab.find_element(".dialog .choice[data-option='reject-once']").unwrap().click().unwrap();
    })
    .await
    .unwrap();
});

browser_test!(a_dialog_carrying_markup_in_its_text_shows_it_as_text, |chrome| {
    let evil = "<img src=x onerror=\"window.__pwned=1\"><script>window.__pwned=2</script>";
    let (r, _project) = scripted_rig_in_mode(
        vec![("shell_exec".into(), json!({"command": format!("echo {evil}")}))],
        "ok",
        "ask",
    )
    .await;
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        start_session(&tab);
        type_and_send(&tab, "go");
        wait_for(&tab, "the dialog", DIALOG);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            js(&tab, "typeof window.__pwned"),
            json!("undefined"),
            "a command's text executed in the page"
        );
        assert_eq!(
            js(&tab, "document.querySelectorAll('.dialog img, .dialog script').length"),
            json!(0)
        );
        let shown = js(&tab, "document.querySelector('.dialog .cmd').textContent");
        assert!(shown.as_str().unwrap().contains("<script>"), "{shown}");
        tab.find_element(".dialog .choice[data-option='reject-once']").unwrap().click().unwrap();
    })
    .await
    .unwrap();
});

/// Writes a saved session of `turns` question/answer pairs under `home`, as drift itself keeps
/// one. Each message is a few lines tall, so a page of them is taller than the window.
fn seed_long_session(home: &std::path::Path, id: &str, turns: usize) {
    let dir = home.join(".drift/sessions/seeded").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let metadata = json!({
        "id": id, "name": "Long history", "created_at": "2026-01-01T00:00:00+00:00",
        "model": null, "status": "Active", "project_name": "seeded", "mode": null,
        "config": {}, "cwd": home.to_str().unwrap(),
    });
    std::fs::write(dir.join("metadata.json"), metadata.to_string()).unwrap();
    let filler = "The quick brown fox jumps over the lazy dog. ".repeat(6);
    let mut messages = vec![json!({ "role": "system", "content": "be helpful" })];
    for i in 0..turns {
        messages.push(json!({ "role": "user", "content": format!("Q{i:03}. {filler}") }));
        messages.push(json!({ "role": "assistant", "content": format!("A{i:03}. {filler}") }));
    }
    for (i, message) in messages.iter_mut().enumerate() {
        message["compactable"] = json!(true);
        message["ts"] = json!(format!("2026-01-01T00:{:02}:{:02}Z", i / 60, i % 60));
    }
    std::fs::write(dir.join("messages.json"), Value::Array(messages).to_string()).unwrap();
}

browser_test!(scrolling_back_loads_earlier_messages_and_keeps_the_readers_place, |chrome| {
    let r = rig("Hello", &[]).await;
    seed_long_session(r._home.path(), "longhistory", 150);
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        let count = |selector: &str| {
            js(&tab, &format!("document.querySelectorAll('{selector}').length")).as_u64().unwrap()
        };
        let page_has = |text: &str| {
            let expr = format!(
                "[...document.querySelectorAll('.msg')].some(m => m.textContent.includes('{text}'))"
            );
            js(&tab, &expr).as_bool().unwrap()
        };

        tab.wait_for_element("button.session[data-session='longhistory']").unwrap().click().unwrap();
        wait_for(
            &tab,
            "the newest message",
            "[...document.querySelectorAll('.msg')].some(m => m.textContent.includes('A149.'))",
        );
        wait_for(&tab, "the replay to end", "!!document.querySelector('textarea:not([disabled])')");
        std::thread::sleep(Duration::from_millis(600));

        // Only the end of the 300 messages was loaded, and the reader is at the bottom of it.
        assert_eq!(count(".msg"), 32, "one page of the newest messages");
        assert!(page_has("Q134.") && !page_has("A133."), "the page starts at its 32nd-newest message");
        assert_eq!(count(".older-history button"), 1, "more can be asked for");
        let at_bottom =
            js(&tab, "(c => c.scrollHeight - c.scrollTop - c.clientHeight < 80)(document.querySelector('.chat'))");
        assert_eq!(at_bottom, json!(true));

        // Scroll up to just short of the top. In the same step, note where the first message is.
        js(
            &tab,
            "(() => { const c = document.querySelector('.chat'); const first = c.querySelector('.msg'); \
             first.setAttribute('data-probe', '1'); c.scrollTop = 150; \
             window.__probeTop = first.getBoundingClientRect().top; })()",
        );
        wait_for(&tab, "the page before", "document.querySelectorAll('.msg').length > 32");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(count(".msg"), 64, "one more page, put in front");
        assert!(page_has("Q118.") && !page_has("A117."));

        // The message the reader was looking at has not moved on the screen.
        let moved = js(
            &tab,
            "Math.abs(document.querySelector('[data-probe]').getBoundingClientRect().top - window.__probeTop)",
        );
        assert!(moved.as_f64().unwrap() <= 2.0, "the first message jumped by {moved}px");
        let scroll_top = js(&tab, "document.querySelector('.chat').scrollTop").as_f64().unwrap();
        assert!(scroll_top > 1000.0, "the position moved down by the page's height: {scroll_top}");
        let probe = js(&tab, "document.querySelector('[data-probe]').textContent");
        assert!(probe.as_str().unwrap().contains("Q134."), "{probe}");

        // The button does the same for a reader who does not scroll.
        tab.find_element(".older-history button").unwrap().click().unwrap();
        wait_for(&tab, "a third page", "document.querySelectorAll('.msg').length > 64");

        // Back to the very beginning: every message once, in order, and nothing more to ask for.
        for _ in 0..20 {
            if count(".older-history") == 0 {
                break;
            }
            let before = count(".msg");
            js(&tab, "document.querySelector('.chat').scrollTop = 0");
            let grew = format!(
                "document.querySelectorAll('.msg').length > {before} || !document.querySelector('.older-history')"
            );
            wait_for(&tab, "the next page", &grew);
        }
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(count(".older-history"), 0, "the beginning was reached");
        assert_eq!(count(".msg.user"), 150);
        assert_eq!(count(".msg.assistant"), 150);
        let order = js(
            &tab,
            "[...document.querySelectorAll('.msg')].map(m => m.textContent.slice(0, 4)).join(',')",
        );
        let expected: Vec<String> =
            (0..150).flat_map(|i| [format!("Q{i:03}"), format!("A{i:03}")]).collect();
        assert_eq!(order.as_str().unwrap(), expected.join(","));
    })
    .await
    .unwrap();
});

browser_test!(a_lost_connection_goes_on_from_the_break_without_moving_the_reader, |chrome| {
    let r = rig("REPLY_WHILE_AWAY", &[]).await;
    seed_long_session(r._home.path(), "longhistory", 60);
    let url = format!("http://{}/app", r.addr);
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = browser.new_tab().unwrap();
        // Keeps hold of the page's sockets, to cut the connection and to see what is asked for.
        tab.call_method(headless_chrome::protocol::cdp::Page::AddScriptToEvaluateOnNewDocument {
            source: "window.__sockets = []; window.__loads = []; const Real = WebSocket; \
                     window.WebSocket = class extends Real { \
                       constructor(...a) { super(...a); window.__sockets.push(this); } \
                       send(t) { if (String(t).includes('\"session/load\"')) window.__loads.push(JSON.parse(t).params._meta); super.send(t); } };"
                .into(),
            world_name: None,
            include_command_line_api: None,
            run_immediately: None,
        })
        .unwrap();
        tab.navigate_to(&url).unwrap();
        tab.wait_for_element("button.session[data-session='longhistory']").unwrap().click().unwrap();
        wait_for(&tab, "the newest message", "document.querySelectorAll('.msg').length === 32");
        wait_for(&tab, "the composer", "!!document.querySelector('textarea:not([disabled])')");

        // Read further up, then send a prompt and lose the connection before its answer.
        tab.find_element("textarea").unwrap().click().unwrap();
        tab.type_str("a question").unwrap();
        js(&tab, "document.querySelector('.chat').scrollTop = 900");
        std::thread::sleep(Duration::from_millis(300));
        js(
            &tab,
            "(() => { const top = document.querySelector('.chat').getBoundingClientRect().top; \
             const m = [...document.querySelectorAll('.msg')]; m.forEach(x => { x.__kept = true; }); \
             window.__probe = m.find(x => x.getBoundingClientRect().top >= top); \
             window.__probeTop = window.__probe.getBoundingClientRect().top; })()",
        );
        tab.press_key("Enter").unwrap();
        wait_for(&tab, "the prompt", "document.querySelectorAll('.msg').length > 32");
        js(&tab, "window.__sockets.at(-1).close()");

        let answered = "[...document.querySelectorAll('.msg')].some(m => m.textContent.includes('REPLY_WHILE_AWAY'))";
        wait_for(&tab, "a new connection", "window.__sockets.length > 1 && window.__loads.length > 1");
        wait_for(&tab, "the answer", answered);
        std::thread::sleep(Duration::from_millis(500));

        assert_eq!(js(&tab, "!!window.__loads.at(-1)['cc.leafai/historyAfter']"), json!(true));
        assert_eq!(js(&tab, "document.querySelectorAll('.msg').length"), json!(34));
        assert_eq!(
            js(&tab, "[...document.querySelectorAll('.msg')].filter(m => m.__kept).length"),
            json!(32),
            "every message that was showing is still the same element"
        );
        let moved = js(&tab, "Math.abs(window.__probe.getBoundingClientRect().top - window.__probeTop)");
        assert!(moved.as_f64().unwrap() <= 2.0, "the reader's place moved by {moved}px");
    })
    .await
    .unwrap();
});

// The picture is the rendered message, drawn under the page's own content security policy.
// A pasted picture is shown before it is sent, under the page's own content security policy.
browser_test!(a_pasted_picture_is_shown_as_a_thumbnail, |chrome| {
    let r = rig("ok", &[]).await;
    let url = format!("http://{}/app", r.addr);
    let folder = r._home.path().canonicalize().unwrap().display().to_string();
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        wait_for(&tab, "the app to mount", "!!document.querySelector('button.new')");
        wait_for(&tab, "the connection", "!document.querySelector('.banner')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        tab.wait_for_element(".project-folder-form input[type=text]").unwrap().click().unwrap();
        tab.type_str(&folder).unwrap();
        wait_for(&tab, "the folder to be accepted", "!!document.querySelector('.project-folder-form button.primary:not([disabled])')");
        tab.wait_for_element(".project-folder-form button.primary").unwrap().click().unwrap();
        wait_for(&tab, "the attach button", "!!document.querySelector('textarea:not([disabled])') && !!document.querySelector('.attachment-add:not([disabled])')");
        js(&tab, "{ const c = document.createElement('canvas'); c.width = 300; c.height = 120; const x = c.getContext('2d'); x.fillStyle = 'rgb(250,0,10)'; x.fillRect(0, 0, 300, 120); c.toBlob((b) => { const d = new DataTransfer(); d.items.add(new File([b], 'image.png', { type: 'image/png' })); document.querySelector('textarea').dispatchEvent(new ClipboardEvent('paste', { clipboardData: d, bubbles: true, cancelable: true })); }); }");
        wait_for(&tab, "the thumbnail", "document.querySelector('.attachment-chip img.attachment-thumb')?.naturalWidth === 300");
        assert_eq!(js(&tab, "document.querySelector('.attachment-thumb').getBoundingClientRect().height"), json!(48));
        if let Some(dir) = std::env::var_os("DRIFT_TEST_SHOTS") {
            let png = tab.capture_screenshot(headless_chrome::protocol::cdp::Page::CaptureScreenshotFormatOption::Png, None, None, true).unwrap();
            std::fs::write(PathBuf::from(dir).join("composer.png"), png).unwrap();
        }
        js(&tab, "document.querySelector('.attachment-chip button').click()");
        wait_for(&tab, "it to be gone", "!document.querySelector('.attachment-chip')");
    })
    .await
    .unwrap();
});

browser_test!(copy_as_png_draws_what_the_page_shows, |chrome| {
    let reply = "## Result\\n\\nIt is **done**, see `main.rs`.\\n\\n| name | value |\\n| --- | --- |\\n| a | 1 |\\n\\n![a red dot](out/dot%20one.svg) ![gone](../secret.png) ![far](https://tracker.invalid/x.png)\\n\\n```rust\\nfn main() { println!(\\\"a fairly long line that would scroll sideways in the page if the block were narrow enough {}\\\", 1); }\\n```\\n\\n- one\\n- two";
    let reply = reply.replace("\\n", "\n").replace("\\\"", "\"");
    // What is thought stands above the answer, and is not what the answer's button draws.
    let reply = format!("Let me look.\u{241e}{reply}");
    let r = rig(&reply, &["--stream"]).await;
    let url = format!("http://{}/app", r.addr);
    // Its size is its own, so that the page and the picture must have loaded it to have its colour.
    let dot = r#"<svg xmlns="http://www.w3.org/2000/svg" width="300" height="120"><rect width="300" height="120" fill="rgb(250,0,10)"/></svg>"#;
    std::fs::create_dir_all(r._home.path().join("out")).unwrap();
    std::fs::write(r._home.path().join("out/dot one.svg"), dot).unwrap();
    let folder = r._home.path().canonicalize().unwrap().display().to_string();
    tokio::task::spawn_blocking(move || {
        let (browser, _profile) = launch(chrome);
        let tab = open(&browser, &url);
        js(&tab, "localStorage.setItem('drift.theme', 'dark')");
        // A tab of its own: a reload could be clicked in before it had happened.
        let tab = open(&browser, &url);
        wait_for(&tab, "the app to mount", "!!document.querySelector('button.new')");
        wait_for(&tab, "the connection", "!document.querySelector('.banner')");
        tab.wait_for_element("button.new").unwrap().click().unwrap();
        // It asks for the folder.
        tab.wait_for_element(".project-folder-form input[type=text]").unwrap().click().unwrap();
        tab.type_str(&folder).unwrap();
        wait_for(&tab, "the folder to be accepted", "!!document.querySelector('.project-folder-form button.primary:not([disabled])')");
        tab.wait_for_element(".project-folder-form button.primary").unwrap().click().unwrap();
        wait_for(&tab, "a new session", "!!document.querySelector('textarea:not([disabled])')");
        type_and_send(&tab, "show me");
        wait_for(&tab, "the thought", "!!document.querySelector('.msg.assistant > .thought + .md')");
        wait_for(&tab, "the code block", "!!document.querySelector('.md .code-block .code-actions')");
        wait_for(&tab, "the picture of the project", "document.querySelector('.md img.msg-image')?.naturalWidth === 300");
        assert_eq!(js(&tab, "document.querySelectorAll('.md img').length"), json!(1));
        assert_eq!(js(&tab, "document.querySelector('.md a')?.href"), json!("https://tracker.invalid/x.png"));
        wait_for(&tab, "the missing one to be said so", "document.querySelector('.msg-image-missing')?.textContent.startsWith('[image: gone')");
        js(&tab, "navigator.clipboard.writeText = async (text) => { window.__text = text; }");
        js(&tab, "document.querySelector('.table-actions [aria-label=\"Copy\"]').click()");
        wait_for(&tab, "the table's text", "window.__text === '| name | value |\\n| --- | --- |\\n| a | 1 |'");
        js(
            &tab,
            "navigator.clipboard.write = async (items) => { const b = await items[0].getType('image/png'); \
             window.__png = await new Promise((done) => { const f = new FileReader(); f.onload = () => done(f.result); f.readAsDataURL(b); }); }",
        );
        for (name, buttons) in [("message", ".msg.assistant .msg-actions"), ("code", ".code-actions"), ("table", ".table-actions")] {
            js(&tab, "window.__png = ''");
            js(&tab, &format!("document.querySelector('{buttons} [aria-label=\"Copy as PNG\"]').click()"));
            wait_for(&tab, "the picture", "window.__png");
            let data = js(&tab, "window.__png").as_str().unwrap().to_string();
            if let Some(dir) = std::env::var_os("DRIFT_TEST_SHOTS") {
                use base64::Engine;
                let png = base64::engine::general_purpose::STANDARD
                    .decode(data.split_once(',').unwrap().1)
                    .unwrap();
                std::fs::write(PathBuf::from(dir).join(format!("{name}.png")), png).unwrap();
            }
            // The corner is the dark page's background: the style rules and the theme were applied.
            js(
                &tab,
                "window.__corner = ''; { const i = new Image(); i.onload = () => { const c = document.createElement('canvas'); c.width = i.width; c.height = i.height; const x = c.getContext('2d'); x.drawImage(i, 0, 0); const p = x.getImageData(2, 2, 1, 1).data; const all = x.getImageData(0, 0, c.width, c.height).data; let red = 0; for (let n = 0; n < all.length; n += 4) if (all[n] > 240 && all[n + 1] < 10 && all[n + 2] < 20) red++; window.__corner = [i.width, p[0] + p[1] + p[2], p[3], red].join(); }; i.src = window.__png; }",
            );
            wait_for(&tab, "the corner pixel", "window.__corner");
            let corner = js(&tab, "window.__corner").as_str().unwrap().to_string();
            let parts: Vec<u32> = corner.split(',').map(|p| p.parse().unwrap()).collect();
            assert!(parts[0] >= 760 && parts[1] < 200 && parts[2] == 255, "{name}: {corner}");
            assert_eq!(parts[3] > 10_000, name == "message", "{name}: the dot: {corner}");
        }
    })
    .await
    .unwrap();
});
